//! Dongle firmware (`dongle` feature): a BLE central that relays one bonded
//! RMK keyboard to a USB host.
//!
//! Toward the keyboard it is a HID-over-GATT client; for everything else it is
//! a relay. The keyboard's host protocol (Rynk frames, or Vial reports with the
//! `vial` feature) passes through unparsed in both directions, so the dongle
//! answers no command of its own and never tracks the protocol. Keymaps and
//! storage stay on the keyboard; the dongle stores only one bond.
//!
//! Two tasks, joined by [`Dongle::run`]:
//! - `ble_task`: the trouble runner, with the scan handler below;
//! - [`DongleCentral::run`]: find a keyboard, connect, secure, relay, repeat.

#[cfg(not(feature = "vial"))]
mod router;
#[cfg(feature = "vial")]
mod vial_router;
use core::cell::Cell;
use core::ops::ControlFlow;

use bt_hci::cmd::le::{LeRand, LeReadLocalSupportedFeatures, LeSetPhy};
use bt_hci::controller::{ControllerCmdAsync, ControllerCmdSync};
use bt_hci::param::{AddrKind, BdAddr, LeAdvEventKind, Status};
use embassy_futures::join::join3;
use embassy_futures::select::{Either, select, select3};
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_deadline, with_timeout};
use rmk_types::connection::UsbState;
#[cfg(not(feature = "vial"))]
use rmk_types::protocol::rynk::{RYNK_BLE_CHUNK_SIZE, RYNK_INPUT_CHAR_UUID, RYNK_OUTPUT_CHAR_UUID, RYNK_SERVICE_UUID};
pub use router::DongleRouter;
#[cfg(feature = "vial")]
use router::VialReport;
use trouble_host::prelude::*;
use usbd_hid::descriptor::{MediaKeyboardReport, SystemControlReport};
#[cfg(feature = "vial")]
use vial_router as router;

use crate::ble_stack::adv::Adv;
use crate::ble_stack::profile::{ProfileManager, set_stack_bond};
use crate::ble_stack::scan::{DONGLE_SCAN_WINDOW, connect, scan_config, start_scan};
#[cfg(feature = "custom_message")]
use crate::ble_stack::{CUSTOM_TO_DONGLE_UUID, CUSTOM_TO_KEYBOARD_UUID};
use crate::ble_stack::{CentralCmds, DONGLE_EVENT_CHAR_UUID, DONGLE_EVENT_SERVICE_UUID, wait_for_stack_started};
use crate::core_traits::Runnable;
use crate::event::{
    ConnectionStatusChangeEvent, DongleEvent, DongleState, DongleStateEvent, EventSubscriber, LedIndicatorEvent,
    SubscribableEvent, publish_event,
};
use crate::hid::{CompositeReportType, KeyboardReport, MOUSE_REPORT_SIZE, MouseReport, Report};
use crate::state::{current_led_indicator, current_usb_state, send_hid_report};
use crate::storage::schema::ProfileInfo;
use crate::{DONGLE_PAIRING_WINDOW_SECS, RawMutex};

/// The dongle relays exactly one keyboard.
const DONGLE_CONNECTIONS_MAX: usize = 1;

/// trouble's `CHANNELS` counts only dynamic L2CAP channels (fixed
/// signalling/ATT/SMP are free); the dongle only talks GATT, so zero.
const DONGLE_L2CAP_CHANNELS_MAX: usize = 0;

/// The trailing `1, 2` are `ADV_SETS` (its default) and `BONDS`: the old bond
/// is pruned only after a new pairing succeeds, so replacing the keyboard
/// briefly holds two — one slot would lose the new bond on reboot.
type DongleBleResources = HostResources<DefaultPacketPool, DONGLE_CONNECTIONS_MAX, DONGLE_L2CAP_CHANNELS_MAX, 1, 2>;

/// What the 4 covers:
/// - the keyboard report service
/// - the host-protocol(rynk or vial) HID service
/// - rynk's custom service
/// - the dongle event service
type Client<'a, C> = GattClient<'a, C, DefaultPacketPool, 4>;

/// The dongle's only profile, holding the bond of the keyboard it relays.
const KEYBOARD_PROFILE: u8 = 0;

/// Which keyboard a connection is to. Decides whether the link pairs or
/// encrypts, and whether a rejected key means the stored bond is dead.
#[derive(Clone, Copy, PartialEq)]
enum Peer {
    /// The keyboard this dongle already holds a bond for.
    Bonded,
    /// A keyboard from a pairing window; it replaces that bond.
    New,
}

/// What the scan handler tells [`DongleCentral`]. Inside the BLE runner it has
/// no access to bonds or profiles, so it only reports; the dongle task decides.
struct ScanHandler {
    /// The bonded keyboard's address to watch; [`DongleCentral::run`] updates it
    /// whenever it re-reads the bond.
    bonded_addr: BlockingMutex<RawMutex, Cell<Option<BdAddr>>>,
    /// The most recent keyboard seen seeking a dongle, and its RSSI.
    seeking_keyboard: Signal<RawMutex, ((AddrKind, BdAddr), i8)>,
    /// The bonded keyboard was seen advertising (anything but seeking). This
    /// blocks adopting a replacement; it never triggers a connect.
    bonded_seen: Signal<RawMutex, ()>,
    /// The bonded keyboard asked for the dongle: a directed advertisement, or
    /// seeking again after clearing its bond. Only this triggers a connect.
    bonded_asked: Signal<RawMutex, ()>,
}

impl ScanHandler {
    fn new() -> Self {
        Self {
            bonded_addr: BlockingMutex::new(Cell::new(None)),
            seeking_keyboard: Signal::new(),
            bonded_seen: Signal::new(),
            bonded_asked: Signal::new(),
        }
    }
    fn on_reports<'a>(&self, reports: impl Iterator<Item = (Address, &'a [u8], i8, bool)>) {
        for (address, data, rssi, directed) in reports {
            let bonded = self.bonded_addr.lock(|addr| addr.get()) == Some(address.addr);
            if Adv::decode(data) == Some(Adv::DongleSeeking) {
                debug!("[dongle] seeking keyboard {:?} rssi {}", address.addr, rssi);
                self.seeking_keyboard.signal(((address.kind, address.addr), rssi));
                // Seeking again means it cleared its bond; the reconnect will re-pair.
                if bonded {
                    self.bonded_asked.signal(());
                }
            } else if bonded {
                self.bonded_seen.signal(());
                // Directed advertisements are only reported to their target: us.
                if directed {
                    self.bonded_asked.signal(());
                }
            }
        }
    }
}

impl EventHandler for ScanHandler {
    fn on_adv_reports(&self, it: LeAdvReportsIter<'_>) {
        self.on_reports(it.map_while(Result::ok).map(|report| {
            (
                Address::new(report.addr_kind, report.addr),
                report.data,
                report.rssi,
                report.event_kind == LeAdvEventKind::AdvDirectInd,
            )
        }));
    }

    #[cfg(feature = "ext_adv")]
    fn on_ext_adv_reports(&self, it: bt_hci::param::LeExtAdvReportsIter<'_>) {
        self.on_reports(it.map_while(Result::ok).map(|report| {
            (
                Address::new(report.addr_kind, report.addr),
                report.data,
                report.rssi,
                report.event_kind.directed(),
            )
        }));
    }
}

/// The dongle runnable. It owns and sizes its own BLE stack — the keyboard
/// side's [`crate::ble::BleTransport`] is not involved, so one build can carry
/// both kinds of binaries. The USB side is a normal [`crate::usb::UsbTransport`]
/// serving the same [`DongleRouter`].
pub struct Dongle<'a, C> {
    /// Taken by `run`, which owns the stack and its resources.
    controller: Option<C>,
    address: [u8; 6],
    router: &'a DongleRouter,
}

impl<'a, C> Dongle<'a, C> {
    /// `router` must be the one this binary's [`crate::usb::UsbTransport`] serves.
    pub fn new(controller: C, address: [u8; 6], router: &'a DongleRouter) -> Self {
        Self {
            controller: Some(controller),
            address,
            router,
        }
    }
}

impl<C> Runnable for Dongle<'_, C>
where
    C: Controller
        + CentralCmds
        + ControllerCmdAsync<LeSetPhy>
        + ControllerCmdSync<LeReadLocalSupportedFeatures>
        + ControllerCmdSync<LeRand>,
{
    async fn run(&mut self) -> ! {
        let controller = self.controller.take().expect("Dongle::run called twice");
        crate::ble_stack::rng::init(&controller).await;
        let mut resources = DongleBleResources::new();
        let stack = trouble_host::new(controller, &mut resources)
            .set_random_address(Address::random(self.address))
            .build();
        let stack = &stack;
        let scan = ScanHandler::new();
        let profile_manager = ProfileManager::new().await;
        set_stack_bond(stack, profile_manager.bond_info(KEYBOARD_PROFILE).map(|bond| bond.info));
        let mut central = DongleCentral {
            stack,
            scan: &scan,
            router: self.router,
            profiles: &profile_manager,
            state: Cell::new(DongleState::default()),
        };

        join3(
            crate::ble_stack::ble_task(stack.runner(), &scan),
            central.run(),
            profile_manager.run(),
        )
        .await;
        unreachable!("Dongle sub-tasks must run forever")
    }
}

/// The dongle's BLE central: the state that outlives one connection.
/// Per-connection state — the link, its GATT client — is passed as arguments.
struct DongleCentral<'b, 's: 'b, C: Controller + ControllerCmdAsync<LeSetPhy>> {
    stack: &'b Stack<'s, C, DefaultPacketPool>,
    scan: &'b ScanHandler,
    router: &'b DongleRouter,
    profiles: &'b ProfileManager<1>,
    /// The last state published, so a path that ends where it began says nothing.
    state: Cell<DongleState>,
}

impl<'b, 's: 'b, C> DongleCentral<'b, 's, C>
where
    C: Controller + CentralCmds + ControllerCmdAsync<LeSetPhy> + ControllerCmdSync<LeReadLocalSupportedFeatures>,
{
    /// Publish current `DongleState` if it is a change.
    fn set_state(&self, state: DongleState) {
        if self.state.replace(state) != state {
            publish_event(DongleStateEvent(state));
        }
    }

    async fn run(&mut self) -> ! {
        wait_for_stack_started().await;

        let bonded = self.profiles.bond_info(KEYBOARD_PROFILE).map(|b| b.info.identity.addr);
        self.scan.bonded_addr.lock(|a| a.set(bonded.map(|addr| addr.addr)));
        // The only chance to pair while a bond exists: one window at boot, so a
        // keyboard the user already set seeking can replace the bonded one.
        if bonded.is_some()
            && let Some((kind, addr)) = self.run_pairing_window().await
            && let Some(conn) = self.connect(Address { kind, addr }).await
        {
            self.run_connection(conn, Peer::New).await;
        }

        loop {
            let bonded = {
                let bond = self.profiles.bond_info(KEYBOARD_PROFILE).map(|b| b.info);
                let addr = bond.as_ref().map(|b| b.identity.addr);
                // Reconcile stack bonds with stored profiles, clearing any unpersisted bond from an aborted pairing.
                set_stack_bond(self.stack, bond);
                addr
            };
            self.scan.bonded_addr.lock(|a| a.set(bonded.map(|addr| addr.addr)));

            if let Some(addr) = bonded {
                self.set_state(DongleState::Searching);
                // Connect only once the keyboard asks for the dongle; its bare address
                // would match its host advertising too. The accept list drops other traffic.
                self.scan.bonded_asked.reset();
                let session = start_scan(self.stack, DONGLE_SCAN_WINDOW, &[addr]).await;
                self.scan.bonded_asked.wait().await;
                session.stop().await;
                if let Some(conn) = self.connect(addr).await {
                    self.run_connection(conn, Peer::Bonded).await;
                }
            } else if let Some((kind, addr)) = self.run_pairing_window().await
                && let Some(conn) = self.connect(Address { kind, addr }).await
            {
                self.run_connection(conn, Peer::New).await;
            }
            Timer::after_millis(500).await;
        }
    }

    async fn connect(&self, address: Address) -> Option<Connection<'b, DefaultPacketPool>> {
        let mut central = self.stack.central();

        let config = ConnectConfig {
            connect_params: RequestedConnParams {
                min_connection_interval: Duration::from_micros(7500),
                max_connection_interval: Duration::from_micros(7500),
                max_latency: 0,
                supervision_timeout: Duration::from_secs(30),
                ..Default::default()
            },
            scan_config: ScanConfig {
                filter_accept_list: &[address],
                ..scan_config(DONGLE_SCAN_WINDOW)
            },
        };
        // If the keyboard is absent the attempt times out; the caller's loop retries.
        match with_timeout(Duration::from_secs(15), connect(&mut central, &config)).await {
            Ok(Ok(conn)) => Some(conn),
            Ok(Err(e)) => {
                debug!("[dongle] connect error: {:?}", e);
                None
            }
            Err(_) => None,
        }
    }

    /// Scan for keyboards seeking a dongle; return the strongest seen within 2s
    /// of the first. Whichever shows up first wins: the bonded keyboard ends the
    /// window with `None`, while a seeker seen before it was set seeking by the
    /// user before the (re)plug — that beats the automatic reconnect.
    async fn run_pairing_window(&self) -> Option<(AddrKind, BdAddr)> {
        info!("[dongle] pairing window open for {}s", DONGLE_PAIRING_WINDOW_SECS);
        self.set_state(DongleState::Pairing);
        self.scan.seeking_keyboard.reset();
        self.scan.bonded_seen.reset();
        let deadline = Instant::now() + Duration::from_secs(DONGLE_PAIRING_WINDOW_SECS as u64);

        let pick = async {
            let (mut best_addr, mut best_rssi) = self.scan.seeking_keyboard.wait().await;
            // Don't wait out the whole window: collect for 2s after the first one.
            let gather = Instant::now() + Duration::from_secs(2);
            while let Ok((addr, rssi)) = with_deadline(gather, self.scan.seeking_keyboard.wait()).await {
                if rssi > best_rssi {
                    (best_addr, best_rssi) = (addr, rssi);
                }
            }
            (best_addr, best_rssi)
        };

        let Ok(session) = with_deadline(deadline, start_scan(self.stack, DONGLE_SCAN_WINDOW, &[])).await else {
            info!("[dongle] pairing window closed, the scanner never started");
            return None;
        };
        let found = match with_deadline(deadline, select(pick, self.scan.bonded_seen.wait())).await {
            Ok(Either::First((addr, rssi))) => {
                info!("[dongle] pairing candidate {:?} (rssi {})", addr.1, rssi);
                Some(addr)
            }
            Ok(Either::Second(())) => {
                debug!("[dongle] bonded keyboard is alive, closing the pairing window");
                None
            }
            Err(_) => {
                info!("[dongle] pairing window closed, no keyboard found");
                None
            }
        };
        // The connect that follows fails unless the controller has fully stopped scanning.
        session.stop().await;
        found
    }

    /// One connection from start to end: secure it, relay over it, and release
    /// everything still held on the host when it drops.
    async fn run_connection(&mut self, conn: Connection<'b, DefaultPacketPool>, peer: Peer) {
        if !self.secure_connection(&conn, peer).await {
            info!("[dongle] securing failed");
        } else if let Ok(client) = Client::new(self.stack, &conn).await {
            // The client task receives notifications and the watcher drains connection
            // events; the relay runs beside them and ends when either one ends.
            select3(
                client.task(),
                self.watch_connection(&conn),
                self.discover_and_relay(
                    #[cfg(not(feature = "vial"))]
                    &conn,
                    &client,
                ),
            )
            .await;

            self.router.link_down();
            release_held_keys().await;
            info!("[dongle] disconnected");
        }
        conn.disconnect();
    }

    /// Keep draining connection events for the connection's whole life: a full
    /// queue drops new events, including the disconnect this returns on.
    async fn watch_connection(&self, conn: &Connection<'_, DefaultPacketPool>) {
        loop {
            match conn.next().await {
                ConnectionEvent::Disconnected { .. } => return,
                ConnectionEvent::RequestConnectionParams(req) => self.accept_conn_params(req).await,
                _ => {}
            }
        }
    }

    async fn accept_conn_params(&self, req: ConnectionParamsRequest) {
        if let Err(e) = req.accept(None, self.stack).await {
            debug!("[dongle] conn param accept error: {:?}", e);
        }
    }

    /// Pair (a new keyboard) or encrypt (the bonded one), then wait for the link
    /// to report it is secure.
    async fn secure_connection(&mut self, conn: &Connection<'_, DefaultPacketPool>, peer: Peer) -> bool {
        // Both sides must be bondable, or neither side gets the bond data and the
        // keyboard would re-pair on every reconnect. Must come before `request_security`.
        if let Err(e) = conn.set_bondable(true) {
            warn!("[dongle] set_bondable error: {:?}", e);
            return false;
        }
        if let Err(e) = conn.request_security() {
            warn!("[dongle] request_security error: {:?}", e);
            return false;
        }
        let mut needs_new_bond = peer == Peer::New;
        loop {
            let event = match with_timeout(Duration::from_secs(30), conn.next()).await {
                // Securing is the only event reader until it returns, so answer these here.
                Ok(ConnectionEvent::RequestConnectionParams(req)) => {
                    self.accept_conn_params(req).await;
                    continue;
                }
                event => event.ok(),
            };
            match decide_secure_event(peer, &mut needs_new_bond, event) {
                SecureDecision::Continue => {}
                SecureDecision::Secured(bond) => {
                    if let Some(bond) = bond {
                        set_stack_bond(self.stack, Some(bond.clone()));
                        self.profiles.set_bond(ProfileInfo {
                            profile: KEYBOARD_PROFILE,
                            removed: false,
                            info: bond,
                            cccd_table: heapless::Vec::new(),
                        });
                    }
                    return true;
                }
                SecureDecision::Failed { drop_bond } => {
                    if drop_bond {
                        self.profiles.clear_bond(KEYBOARD_PROFILE);
                    }
                    return false;
                }
            }
        }
    }

    /// Discover and subscribe, then relay. `None` means setup failed, which
    /// ends the connection.
    async fn discover_and_relay(
        &self,
        #[cfg(not(feature = "vial"))] conn: &Connection<'_, DefaultPacketPool>,
        client: &Client<'_, C>,
    ) -> Option<()> {
        let chars = KeyboardCharacteristics::discover(client).await?;
        chars.subscribe(client).await?;
        // One catch-all listener for every subscription — one queue, routed by handle.
        let mut listener = client.listen_all().ok()?;

        self.router.link_up();
        self.set_state(DongleState::Connected);
        info!("[dongle] relaying");
        self.relay(
            #[cfg(not(feature = "vial"))]
            conn,
            client,
            &mut listener,
            &chars,
        )
        .await;
        Some(())
    }

    /// Relay both directions until this future is dropped. `NOTIF_MTU` is
    /// trouble's notification buffer size, taken from the listener type;
    /// writing the number out here would tie RMK to one trouble build.
    async fn relay<const NOTIF_MTU: usize>(
        &self,
        #[cfg(not(feature = "vial"))] conn: &Connection<'_, DefaultPacketPool>,
        client: &Client<'_, C>,
        listener: &mut NotificationListener<'_, NOTIF_MTU>,
        chars: &KeyboardCharacteristics,
    ) {
        // Largest single write to the Rynk characteristic: ATT MTU minus the
        // 3-byte write header. Vial reports are 32 bytes and are sent whole.
        #[cfg(not(feature = "vial"))]
        let chunk_size = RYNK_BLE_CHUNK_SIZE
            .min((conn.att_mtu() as usize).saturating_sub(3))
            .max(1);

        let keyboard_to_host = async {
            loop {
                let notification = listener.next().await;
                let (handle, data) = (notification.handle(), notification.as_ref());
                #[cfg(feature = "custom_message")]
                let is_custom_message = chars.custom_to_dongle.as_ref().is_some_and(|ch| ch.handle == handle);
                #[cfg(not(feature = "custom_message"))]
                let is_custom_message = false;
                // The config stream is the only one not parsed; it goes straight to the host.
                if handle == chars.config_input.handle {
                    // A full pipe usually means the host is a moment behind, so wait 20ms at most.
                    #[cfg(not(feature = "vial"))]
                    if with_timeout(Duration::from_millis(20), self.router.to_host.write_all(data))
                        .await
                        .is_err()
                    {
                        // Send a frame delimiter so the host drops the cut-off frame and resyncs.
                        let _ = self.router.to_host.try_write(&[0]);
                        warn!("[dongle] host config stream overflow, dropping bytes");
                    }
                    // Each report stands alone: dropping one loses that reply, nothing else.
                    #[cfg(feature = "vial")]
                    match VialReport::try_from(data) {
                        Ok(report) => {
                            if self.router.to_host.try_send(report).is_err() {
                                warn!("[dongle] host reply queue full, dropping a reply");
                            }
                        }
                        Err(_) => warn!("[dongle] non-report-size vial notify dropped"),
                    }
                } else if is_custom_message {
                    // The dongle is an end of the chain: nothing to forward to.
                    #[cfg(feature = "custom_message")]
                    match postcard::from_bytes::<crate::custom_message::CustomMessage>(data) {
                        // An end of the chain: it delivers what names it and has nowhere
                        // to relay the rest to.
                        Ok(message) => {
                            if message.target == crate::custom_message::CustomMessageTarget::Dongle {
                                publish_event(message);
                            }
                        }
                        Err(_) => warn!("[dongle] undecodable custom message dropped"),
                    }
                } else if chars.event.as_ref().is_some_and(|ch| ch.handle == handle) {
                    // One notification is one whole event, so there is nothing to reassemble.
                    match postcard::from_bytes::<DongleEvent>(data) {
                        Ok(event) => publish_event(event),
                        Err(_) => warn!("[dongle] undecodable event notify dropped"),
                    }
                } else if let Some(report) = chars.report(handle, data) {
                    send_hid_report(report).await;
                }
            }
        };

        // Like a BLE host, report whether this dongle's host listens through the
        // HID Control Point: 0 suspends, 1 resumes. A new link starts unsuspended,
        // so only changes are sent.
        let host_state_to_keyboard = async {
            let mut changes = ConnectionStatusChangeEvent::subscriber();
            let mut last_sent = Some(true);
            loop {
                let listening = current_usb_state() == UsbState::Configured;
                if last_sent != Some(listening)
                    && client
                        .write_characteristic_without_response(&chars.hid_control_point, &[listening as u8])
                        .await
                        .is_ok()
                {
                    last_sent = Some(listening);
                }
                changes.next_event().await;
            }
        };

        let led_to_keyboard = async {
            let mut led_events = LedIndicatorEvent::subscriber();
            let mut bits = current_led_indicator().into_bits();
            let mut last_sent = None;
            loop {
                if last_sent != Some(bits)
                    && client
                        .write_characteristic_without_response(&chars.keyboard_output, &[bits])
                        .await
                        .is_ok()
                {
                    last_sent = Some(bits);
                }
                bits = led_events.next_event().await.0.into_bits();
            }
        };

        // One characteristic write per loop turn: Rynk reads one write's worth of
        // bytes (the read does the chunking); Vial takes one unsplittable report.
        #[cfg(not(feature = "vial"))]
        let mut request = [0u8; RYNK_BLE_CHUNK_SIZE];
        let request_to_keyboard = async {
            loop {
                #[cfg(not(feature = "vial"))]
                {
                    let n = self.router.to_keyboard.read(&mut request[..chunk_size]).await;
                    let _ = client
                        .write_characteristic_without_response(&chars.config_output, &request[..n])
                        .await;
                }
                #[cfg(feature = "vial")]
                {
                    let report = self.router.to_keyboard.receive().await;
                    let _ = client
                        .write_characteristic_without_response(&chars.config_output, &report)
                        .await;
                }
            }
        };

        // Independent loops, not one combined one: an LED update must not wait
        // behind a config write, or the other way around.
        #[cfg(not(feature = "custom_message"))]
        embassy_futures::select::select4(
            keyboard_to_host,
            host_state_to_keyboard,
            led_to_keyboard,
            request_to_keyboard,
        )
        .await;
        #[cfg(feature = "custom_message")]
        embassy_futures::select::select5(
            keyboard_to_host,
            host_state_to_keyboard,
            led_to_keyboard,
            request_to_keyboard,
            async {
                let Some(characteristic) = chars.custom_to_keyboard.as_ref() else {
                    return core::future::pending().await;
                };
                // The dongle has one link, so everything queued goes out on it.
                crate::custom_message::forward(None, async |encoded| {
                    client
                        .write_characteristic_without_response(characteristic, encoded)
                        .await
                })
                .await
            },
        )
        .await;
    }
}

/// The characteristics the relay needs on the keyboard.
struct KeyboardCharacteristics {
    keyboard_input: Characteristic<[u8]>,
    keyboard_output: Characteristic<[u8]>,
    /// HID Control Point: whether the dongle's host is suspended.
    hid_control_point: Characteristic<[u8]>,
    mouse: Characteristic<[u8]>,
    media: Characteristic<[u8]>,
    system: Characteristic<[u8]>,
    /// The host-protocol pair: from rynk's custom service, or the two 32-byte
    /// report characteristics of vial's own HID service.
    config_input: Characteristic<[u8]>,
    config_output: Characteristic<[u8]>,
    /// `None` on a keyboard whose firmware has no event service; the relay
    /// works without it, there is just nothing to publish.
    event: Option<Characteristic<[u8]>>,
    /// `None` on a keyboard built without `custom_message`.
    #[cfg(feature = "custom_message")]
    custom_to_dongle: Option<Characteristic<[u8]>>,
    #[cfg(feature = "custom_message")]
    custom_to_keyboard: Option<Characteristic<[u8]>>,
}

impl KeyboardCharacteristics {
    /// Discover the HID and host-protocol services. Report characteristics all
    /// share UUID 0x2A4D; like any HID-over-GATT host, the dongle tells them
    /// apart by their Report Reference descriptor.
    async fn discover<C: Controller>(client: &Client<'_, C>) -> Option<Self> {
        let mut hid_services = client
            .services_by_uuid(&Uuid::new_short(0x1812))
            .await
            .ok()?
            .into_iter();
        let hid_service = hid_services.next()?;
        let mut hid = ReportCharacteristics::discover(client, &hid_service).await?;
        let keyboard_input = hid.take(CompositeReportType::Keyboard as u8, 1)?;
        let keyboard_output = hid.take(CompositeReportType::Keyboard as u8, 2)?;
        let mouse = hid.take(CompositeReportType::Mouse as u8, 1)?;
        let media = hid.take(CompositeReportType::Media as u8, 1)?;
        let system = hid.take(CompositeReportType::System as u8, 1)?;
        let hid_control_point = client
            .characteristic_by_uuid::<[u8]>(&hid_service, &Uuid::new_short(0x2a4c))
            .await
            .ok()?;

        #[cfg(not(feature = "vial"))]
        let (config_input, config_output) = {
            let rynk = client
                .services_by_uuid(&RYNK_SERVICE_UUID.into())
                .await
                .ok()?
                .into_iter()
                .next()?;
            (
                client
                    .characteristic_by_uuid::<[u8]>(&rynk, &RYNK_INPUT_CHAR_UUID.into())
                    .await
                    .ok()?,
                client
                    .characteristic_by_uuid::<[u8]>(&rynk, &RYNK_OUTPUT_CHAR_UUID.into())
                    .await
                    .ok()?,
            )
        };
        // Vial's own HID service carries one report with no id: input and output.
        #[cfg(feature = "vial")]
        let (config_input, config_output) = {
            let mut vial = ReportCharacteristics::discover(client, &hid_services.next()?).await?;
            (vial.take(0, 1)?, vial.take(0, 2)?)
        };

        let mut event = None;
        #[cfg(feature = "custom_message")]
        let mut custom_to_dongle = None;
        #[cfg(feature = "custom_message")]
        let mut custom_to_keyboard = None;
        if let Ok(services) = client.services_by_uuid(&DONGLE_EVENT_SERVICE_UUID.into()).await
            && let Some(service) = services.into_iter().next()
        {
            event = client
                .characteristic_by_uuid::<[u8]>(&service, &DONGLE_EVENT_CHAR_UUID.into())
                .await
                .ok();
            #[cfg(feature = "custom_message")]
            {
                custom_to_dongle = client
                    .characteristic_by_uuid::<[u8]>(&service, &CUSTOM_TO_DONGLE_UUID.into())
                    .await
                    .ok();
                custom_to_keyboard = client
                    .characteristic_by_uuid::<[u8]>(&service, &CUSTOM_TO_KEYBOARD_UUID.into())
                    .await
                    .ok();
            }
        }

        Some(Self {
            keyboard_input,
            keyboard_output,
            hid_control_point,
            mouse,
            media,
            system,
            config_input,
            config_output,
            event,
            #[cfg(feature = "custom_message")]
            custom_to_dongle,
            #[cfg(feature = "custom_message")]
            custom_to_keyboard,
        })
    }

    /// Subscribe to everything the keyboard notifies on by writing each CCCD once.
    async fn subscribe<C: Controller>(&self, client: &Client<'_, C>) -> Option<()> {
        for ch in [
            &self.keyboard_input,
            &self.mouse,
            &self.media,
            &self.system,
            &self.config_input,
        ]
        .into_iter()
        .chain(self.event.as_ref())
        .chain({
            #[cfg(feature = "custom_message")]
            {
                self.custom_to_dongle.as_ref()
            }
            #[cfg(not(feature = "custom_message"))]
            {
                None
            }
        }) {
            if let Some(cccd) = ch.cccd_handle {
                client.write_handle(cccd, &[0x01, 0x00]).await.ok()?;
            }
        }
        Some(())
    }

    /// The HID report a notification carries, or `None`. BLE report bytes match
    /// the USB layout, so the handle alone tells the report type.
    fn report(&self, handle: u16, data: &[u8]) -> Option<Report> {
        if handle == self.keyboard_input.handle && data.len() >= 8 {
            Some(Report::KeyboardReport(KeyboardReport {
                modifier: data[0],
                reserved: 0,
                leds: 0,
                keycodes: data[2..8].try_into().unwrap(),
            }))
        } else if handle == self.mouse.handle && data.len() >= MOUSE_REPORT_SIZE {
            Some(Report::MouseReport(MouseReport {
                buttons: data[0],
                x: i16::from_le_bytes([data[1], data[2]]),
                y: i16::from_le_bytes([data[3], data[4]]),
                wheel: i16::from_le_bytes([data[5], data[6]]),
                pan: i16::from_le_bytes([data[7], data[8]]),
            }))
        } else if handle == self.media.handle && data.len() >= 2 {
            Some(Report::MediaKeyboardReport(MediaKeyboardReport {
                usage_id: u16::from_le_bytes([data[0], data[1]]),
            }))
        } else if handle == self.system.handle && !data.is_empty() {
            Some(Report::SystemControlReport(SystemControlReport { usage_id: data[0] }))
        } else {
            None
        }
    }
}

/// The report characteristics of one HID service, keyed by their Report
/// Reference `(report_id, report_type)`: report_type 1 is input, 2 is output.
struct ReportCharacteristics(heapless::LinearMap<(u8, u8), Characteristic<[u8]>, 8>);

impl ReportCharacteristics {
    /// Two ATT exchanges: characteristic discovery, then one Read By Type that
    /// returns every Report Reference descriptor in the service.
    async fn discover<C: Controller>(client: &Client<'_, C>, service: &ServiceHandle) -> Option<Self> {
        // 16 leaves room beyond the 9 characteristics `HidService` declares today.
        let mut characteristics = client.characteristics::<16>(service).await.ok()?;
        let mut reports = heapless::LinearMap::new();
        let report_reference = Uuid::new_short(0x2908);
        let (start, end) = service.handle_range().into_inner();
        client
            .read_by_type(start, end, &report_reference, |descriptor_handle, reference| {
                // A descriptor sits inside the handle range of the characteristic it describes.
                let owner = characteristics
                    .iter()
                    .position(|c| (c.handle..=c.end_handle).contains(&descriptor_handle));
                if let Some(i) = owner
                    && let &[report_id, report_type] = reference
                {
                    let _ = reports.insert((report_id, report_type), characteristics.swap_remove(i));
                }
                ControlFlow::<()>::Continue(())
            })
            .await
            .ok()?;
        Some(Self(reports))
    }

    /// The characteristic carrying this report, moved out of the set.
    fn take(&mut self, report_id: u8, report_type: u8) -> Option<Characteristic<[u8]>> {
        self.0.remove(&(report_id, report_type))
    }
}

#[cfg_attr(test, derive(Debug, PartialEq))]
enum SecureDecision {
    Continue,
    Secured(Option<BondInformation>),
    Failed { drop_bond: bool },
}

fn decide_secure_event(peer: Peer, needs_new_bond: &mut bool, event: Option<ConnectionEvent>) -> SecureDecision {
    match event {
        // Save the new bond — also when the bonded keyboard cleared its side
        // and re-paired, otherwise we keep an old key nothing accepts anymore.
        Some(ConnectionEvent::PairingComplete { bond: Some(bond), .. }) => SecureDecision::Secured(Some(bond)),
        // Stored bond was rejected; trouble starts fresh pairing on this link.
        Some(ConnectionEvent::BondLost) => {
            *needs_new_bond = true;
            SecureDecision::Continue
        }
        // Encryption can precede pairing completion. Only a link still using
        // its saved bond may finish without a new key; otherwise reconnect.
        Some(ConnectionEvent::PairingComplete { bond: None, .. }) => {
            if *needs_new_bond {
                SecureDecision::Failed {
                    drop_bond: peer == Peer::Bonded,
                }
            } else {
                SecureDecision::Secured(None)
            }
        }
        Some(ConnectionEvent::Encrypted { bond: Some(_), .. }) if !*needs_new_bond => SecureDecision::Secured(None),
        Some(ConnectionEvent::PairingFailed(e)) => {
            warn!("[dongle] pairing failed: {:?}", e);
            SecureDecision::Failed {
                drop_bond: peer == Peer::Bonded,
            }
        }
        // A keyboard that cleared its side rejects our key at the link layer,
        // so the rejection arrives here, not as `PairingFailed`. The stored
        // key is dead either way: drop it, and the next loop opens a pairing window.
        Some(ConnectionEvent::Disconnected { reason }) => {
            let drop_bond = peer == Peer::Bonded && (*needs_new_bond || reason == Status::AUTHENTICATION_FAILURE);
            if drop_bond {
                warn!("[dongle] bonded keyboard refused our key, dropping the bond");
            }
            SecureDecision::Failed { drop_bond }
        }
        None => SecureDecision::Failed {
            drop_bond: peer == Peer::Bonded && *needs_new_bond,
        },
        Some(_) => SecureDecision::Continue,
    }
}

/// Release whatever the keyboard was holding when the link dropped, so nothing
/// stays stuck down on the host.
async fn release_held_keys() {
    for report in [
        Report::KeyboardReport(KeyboardReport::default()),
        Report::MouseReport(MouseReport {
            buttons: 0,
            x: 0,
            y: 0,
            wheel: 0,
            pan: 0,
        }),
        Report::MediaKeyboardReport(MediaKeyboardReport { usage_id: 0 }),
        Report::SystemControlReport(SystemControlReport { usage_id: 0 }),
    ] {
        send_hid_report(report).await;
    }
}

#[cfg(test)]
mod tests {
    use bt_hci::FromHciBytes;
    #[cfg(not(feature = "ext_adv"))]
    use bt_hci::param::LeAdvReports as RawReports;
    #[cfg(feature = "ext_adv")]
    use bt_hci::param::LeExtAdvReports as RawReports;

    use super::*;

    const BONDED: [u8; 6] = [1, 2, 3, 4, 5, 6];
    const OTHER: [u8; 6] = [7, 8, 9, 10, 11, 12];

    const ADV_IND: u8 = 0;
    const ADV_DIRECT_IND: u8 = 1;

    /// Flags + manufacturer-specific data naming a dongle-seeking advertisement (see `Adv::build`).
    const SEEKING_DATA: &[u8] = &[0x02, 0x01, 0x04, 0x04, 0xFF, 0x53, 0x52, 0x01];
    /// A host advertisement carries no RMK payload; flags alone stand in for it.
    const HOST_DATA: &[u8] = &[0x02, 0x01, 0x06];

    /// Deliver the same legacy PDU through the selected HCI report format.
    fn report(handler: &ScanHandler, event_kind: u8, addr: [u8; 6], data: &[u8]) {
        let mut bytes = std::vec![1];
        #[cfg(not(feature = "ext_adv"))]
        bytes.extend([event_kind, 1]);
        #[cfg(feature = "ext_adv")]
        bytes.extend([if event_kind == ADV_DIRECT_IND { 0x15 } else { 0x13 }, 0, 1]);
        bytes.extend_from_slice(&addr);
        #[cfg(feature = "ext_adv")]
        bytes.extend([1, 0, 0xFF, 0x7F, 0xC0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        bytes.push(data.len() as u8);
        bytes.extend_from_slice(data);
        #[cfg(not(feature = "ext_adv"))]
        bytes.push(0xC0);
        let (reports, _) = RawReports::from_hci_bytes(&bytes).unwrap();
        #[cfg(feature = "ext_adv")]
        handler.on_ext_adv_reports(reports.iter());
        #[cfg(not(feature = "ext_adv"))]
        handler.on_adv_reports(reports.iter());
    }

    fn bonded_handler() -> ScanHandler {
        let handler = ScanHandler::new();
        handler.bonded_addr.lock(|a| a.set(Some(BdAddr::new(BONDED))));
        handler
    }

    #[test]
    fn a_host_advertisement_blocks_adoption_but_never_triggers_a_connect() {
        let handler = bonded_handler();
        report(&handler, ADV_IND, BONDED, HOST_DATA);
        assert!(handler.bonded_seen.signaled());
        assert!(!handler.bonded_asked.signaled());
    }

    #[test]
    fn a_directed_advertisement_triggers_the_connect() {
        let handler = bonded_handler();
        report(&handler, ADV_DIRECT_IND, BONDED, &[]);
        assert!(handler.bonded_asked.signaled());
        assert!(handler.bonded_seen.signaled());
    }

    #[test]
    fn the_bonded_keyboard_seeking_again_triggers_the_connect() {
        let handler = bonded_handler();
        report(&handler, ADV_IND, BONDED, SEEKING_DATA);
        assert!(handler.seeking_keyboard.signaled());
        assert!(handler.bonded_asked.signaled());
        // Seeking does not count as "seen": it competes in the window's RSSI pick instead.
        assert!(!handler.bonded_seen.signaled());
    }

    #[test]
    fn another_keyboard_is_a_pairing_candidate_and_nothing_more() {
        let handler = bonded_handler();
        report(&handler, ADV_IND, OTHER, SEEKING_DATA);
        report(&handler, ADV_DIRECT_IND, OTHER, &[]);
        assert!(handler.seeking_keyboard.signaled());
        assert!(!handler.bonded_seen.signaled());
        assert!(!handler.bonded_asked.signaled());
    }

    fn test_bond() -> BondInformation {
        BondInformation::new(
            Identity {
                addr: Address::random(BONDED),
                irk: None,
            },
            LongTermKey(42),
            SecurityLevel::Encrypted,
            true,
        )
    }

    #[test]
    fn new_peer_requires_saved_bond_before_securing() {
        let bond = test_bond();
        let mut needs_new_bond = true;

        assert_eq!(
            decide_secure_event(
                Peer::New,
                &mut needs_new_bond,
                Some(ConnectionEvent::Encrypted {
                    security_level: SecurityLevel::Encrypted,
                    bond: None,
                }),
            ),
            SecureDecision::Continue,
        );
        assert_eq!(
            decide_secure_event(
                Peer::New,
                &mut needs_new_bond,
                Some(ConnectionEvent::PairingComplete {
                    security_level: SecurityLevel::Encrypted,
                    bond: None,
                }),
            ),
            SecureDecision::Failed { drop_bond: false },
        );
        assert_eq!(
            decide_secure_event(
                Peer::New,
                &mut needs_new_bond,
                Some(ConnectionEvent::PairingComplete {
                    security_level: SecurityLevel::Encrypted,
                    bond: Some(bond.clone()),
                }),
            ),
            SecureDecision::Secured(Some(bond)),
        );
    }

    #[test]
    fn bonded_peer_fast_paths_saved_bond_and_requires_new_bond_after_bond_lost() {
        let bond = test_bond();

        let mut needs_new_bond = false;
        assert_eq!(
            decide_secure_event(
                Peer::Bonded,
                &mut needs_new_bond,
                Some(ConnectionEvent::PairingComplete {
                    security_level: SecurityLevel::Encrypted,
                    bond: None,
                }),
            ),
            SecureDecision::Secured(None),
        );
        assert_eq!(
            decide_secure_event(
                Peer::Bonded,
                &mut needs_new_bond,
                Some(ConnectionEvent::Encrypted {
                    security_level: SecurityLevel::Encrypted,
                    bond: Some(bond.clone()),
                }),
            ),
            SecureDecision::Secured(None),
        );
        // Encryption without a resumed bond belongs to an active pairing flow; wait for PairingComplete.
        assert_eq!(
            decide_secure_event(
                Peer::Bonded,
                &mut needs_new_bond,
                Some(ConnectionEvent::Encrypted {
                    security_level: SecurityLevel::Encrypted,
                    bond: None,
                }),
            ),
            SecureDecision::Continue,
        );

        assert_eq!(
            decide_secure_event(Peer::Bonded, &mut needs_new_bond, Some(ConnectionEvent::BondLost)),
            SecureDecision::Continue,
        );
        assert!(needs_new_bond);
        assert_eq!(
            decide_secure_event(
                Peer::Bonded,
                &mut needs_new_bond,
                Some(ConnectionEvent::Encrypted {
                    security_level: SecurityLevel::Encrypted,
                    bond: Some(bond.clone()),
                }),
            ),
            SecureDecision::Continue,
        );
        assert_eq!(
            decide_secure_event(
                Peer::Bonded,
                &mut needs_new_bond,
                Some(ConnectionEvent::PairingComplete {
                    security_level: SecurityLevel::Encrypted,
                    bond: None,
                }),
            ),
            SecureDecision::Failed { drop_bond: true },
        );
        assert_eq!(
            decide_secure_event(
                Peer::Bonded,
                &mut needs_new_bond,
                Some(ConnectionEvent::Disconnected {
                    reason: Status::REMOTE_USER_TERMINATED_CONN,
                }),
            ),
            SecureDecision::Failed { drop_bond: true },
        );
        assert_eq!(
            decide_secure_event(Peer::Bonded, &mut needs_new_bond, None),
            SecureDecision::Failed { drop_bond: true },
        );
        assert_eq!(
            decide_secure_event(
                Peer::Bonded,
                &mut needs_new_bond,
                Some(ConnectionEvent::PairingComplete {
                    security_level: SecurityLevel::Encrypted,
                    bond: Some(bond.clone()),
                }),
            ),
            SecureDecision::Secured(Some(bond)),
        );
    }

    #[test]
    fn bonded_peer_drops_bond_only_on_auth_or_pairing_failure() {
        let mut needs_new_bond = false;
        assert_eq!(
            decide_secure_event(
                Peer::Bonded,
                &mut needs_new_bond,
                Some(ConnectionEvent::Disconnected {
                    reason: Status::AUTHENTICATION_FAILURE,
                }),
            ),
            SecureDecision::Failed { drop_bond: true },
        );
        assert_eq!(
            decide_secure_event(
                Peer::Bonded,
                &mut needs_new_bond,
                Some(ConnectionEvent::Disconnected {
                    reason: Status::CONN_TIMEOUT,
                }),
            ),
            SecureDecision::Failed { drop_bond: false },
        );
        assert_eq!(
            decide_secure_event(Peer::Bonded, &mut needs_new_bond, None),
            SecureDecision::Failed { drop_bond: false },
        );
        assert_eq!(
            decide_secure_event(
                Peer::Bonded,
                &mut needs_new_bond,
                Some(ConnectionEvent::PairingFailed(trouble_host::Error::Timeout)),
            ),
            SecureDecision::Failed { drop_bond: true },
        );
        let mut new_peer = true;
        assert_eq!(
            decide_secure_event(
                Peer::New,
                &mut new_peer,
                Some(ConnectionEvent::PairingFailed(trouble_host::Error::Timeout)),
            ),
            SecureDecision::Failed { drop_bond: false },
        );
    }
}
