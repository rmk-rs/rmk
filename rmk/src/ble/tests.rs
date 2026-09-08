use std::sync::{Mutex, OnceLock};

use embassy_futures::select::select3;
use embassy_time::{Duration, MockDriver, Timer};
use rmk_types::battery::{BatteryStatus, ChargeState};
use rmk_types::ble::{BleState, BleStatus};
use trouble_host::prelude::characteristic;

use super::fake_hci::FakeController;
use crate::event::{Axis, AxisEvent, AxisValType, KeyboardEvent, PointingEvent, publish_event};
use crate::state::current_ble_status;
use crate::storage::schema::ProfileInfo;
use crate::test_support::test_block_on as block_on;

#[cfg(all(feature = "dongle", feature = "custom_message"))]
#[test]
fn custom_messages_survive_gatt_write_staging() {
    use postcard::experimental::max_size::MaxSize;

    use crate::custom_message::{CustomMessage, CustomMessageTarget};

    for target in [CustomMessageTarget::Central, CustomMessageTarget::Peripherals] {
        for len in [0, 30, 31, crate::MAX_CUSTOM_MESSAGE_SIZE]
            .into_iter()
            .filter(|len| *len <= crate::MAX_CUSTOM_MESSAGE_SIZE)
        {
            let payload = vec![0xA5; len];
            let message = CustomMessage::new(&payload, target).unwrap();
            let mut wire = [0; CustomMessage::POSTCARD_MAX_SIZE];
            let encoded = postcard::to_slice(&message, &mut wire).unwrap();
            let mut staged = [0; super::GATT_WRITE_BUFFER_SIZE];
            let copied = encoded.len().min(staged.len());
            staged[..copied].copy_from_slice(&encoded[..copied]);
            let decoded = postcard::from_bytes::<CustomMessage>(&staged[..copied])
                .expect("a valid custom message must survive GATT write staging");
            assert_eq!(decoded.data.as_slice(), payload);
            assert_eq!(decoded.target, target);
        }
    }
}

fn ble_status_test_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Keep HCI setup pending to exercise the keyboard's outer deadline.
fn with_stalled_keyboard(bonds: &[ProfileInfo], test: impl core::future::Future<Output = ()>) {
    with_keyboard(FakeController::stalled(), bonds, test);
}

fn with_keyboard(hci: FakeController, bonds: &[ProfileInfo], test: impl core::future::Future<Output = ()>) {
    with_battery_config(hci, bonds, crate::config::BleBatteryConfig::disabled(), test);
}

fn with_battery_config(
    hci: FakeController,
    bonds: &[ProfileInfo],
    battery: crate::config::BleBatteryConfig,
    test: impl core::future::Future<Output = ()>,
) {
    use super::{CONNECTIONS_MAX, DefaultPacketPool, HostResources, L2CAP_CHANNELS_MAX, TOTAL_BLE_PROFILES};
    use crate::config::DeviceConfig;
    use crate::core_traits::Runnable;
    use crate::storage::schema::StorageItem;
    use crate::storage::{Storage, async_flash_wrapper};
    use crate::test_support::InMemoryFlash;

    let _guard = ble_status_test_lock().lock().unwrap();
    crate::ble_stack::rng::seed([7; 32]);
    crate::test_support::clear_flash_channel();
    crate::test_support::reset_connection_status();
    crate::channel::BLE_PROFILE_CHANNEL.clear();
    let mut resources =
        HostResources::<DefaultPacketPool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX, 1, TOTAL_BLE_PROFILES>::new();
    let stack = trouble_host::new(hci, &mut resources).build();
    block_on(select3(
        super::run_ble_keyboard(
            &stack,
            [1, 2, 3, 4, 5, 0xC6],
            &DeviceConfig::default(),
            &battery,
            #[cfg(feature = "host")]
            None,
        ),
        async {
            let flash = InMemoryFlash::<16_384, 4_096, 1>::new();
            let mut storage = Storage::new(async_flash_wrapper(flash), &Default::default()).await;
            for bond in bonds {
                storage.put(StorageItem::BondInfo(bond.clone())).await.unwrap();
            }
            storage.run().await;
        },
        test,
    ));
}

#[test]
fn pairing_current_profile_restores_bond_when_reselected_or_on_timeout() {
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};
    use crate::state::wait_for_connection_status;
    use crate::storage::read;
    use crate::storage::schema::{ProfileInfo, StorageKey, StorageValue};

    let bond = ProfileInfo {
        cccd_table: heapless::Vec::from_slice(&[1, 2]).unwrap(),
        ..Default::default()
    };
    with_stalled_keyboard(core::slice::from_ref(&bond), async {
        wait_for_connection_status(|s| s.selected_profile().state == BleState::Advertising).await;
        assert!(current_ble_status().bonded);

        // Holding the profile key of the selected profile.
        BLE_PROFILE_CHANNEL.send(BleProfileAction::Switch(0)).await;
        BLE_PROFILE_CHANNEL.send(BleProfileAction::Disconnect(0)).await;
        embassy_time::with_timeout(
            Duration::from_millis(20),
            wait_for_connection_status(|s| s.selected == 0 && !s.selected_profile().bonded),
        )
        .await
        .expect("holding the current profile key must start re-pairing");

        BLE_PROFILE_CHANNEL.send(BleProfileAction::Switch(0)).await;
        embassy_time::with_timeout(
            Duration::from_millis(20),
            wait_for_connection_status(|s| s.selected_profile().bonded),
        )
        .await
        .expect("selecting the profile again must cancel re-pairing");

        BLE_PROFILE_CHANNEL.send(BleProfileAction::Disconnect(0)).await;
        wait_for_connection_status(|s| !s.selected_profile().bonded).await;

        MockDriver::get().advance(Duration::from_secs(300));
        let expired = wait_for_connection_status(|s| s.selected_profile().state == BleState::Inactive).await;
        assert!(expired.selected_profile().bonded);
        let Some(StorageValue::BondInfo(saved)) = read(StorageKey::BondInfo(0)).await.unwrap() else {
            panic!("re-pairing must preserve the stored bond");
        };
        assert_eq!(saved, bond);
    });
}

#[test]
fn cycling_uses_available_host_profiles() {
    use crate::channel::BLE_PROFILE_CHANNEL;
    use crate::channel::BleProfileAction::{ClearBond, Next, Previous};
    use crate::state::{current_profile, wait_for_connection_status};

    with_stalled_keyboard(&[], async {
        wait_for_connection_status(|s| s.selected_profile().state == BleState::Advertising).await;
        for (action, expected) in [(Previous, crate::NUM_BLE_PROFILES.saturating_sub(1) as u8), (Next, 0)] {
            BLE_PROFILE_CHANNEL.send(action).await;
            // The one-slot queue makes this wait until the preceding action was consumed.
            BLE_PROFILE_CHANNEL.send(ClearBond(Some(0))).await;
            assert_eq!(current_profile(), expected);
        }
    });
}

#[test]
fn forgetting_the_selected_profile_advertises_for_a_new_host() {
    use crate::ble_stack::profile::ProfileManager;
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};
    use crate::storage::read;
    use crate::storage::schema::{StorageKey, StorageValue};

    let hci = FakeController::default();
    with_keyboard(hci.clone(), &[bond(0, HOST_A)], async {
        advertising(&hci, 0).await;
        BLE_PROFILE_CHANNEL.send(BleProfileAction::ClearBond(Some(0))).await;
        advertising(&hci, 1).await;
        assert!(!current_ble_status().bonded);
        embassy_time::Timer::after_millis(10).await;
        let Some(StorageValue::BondInfo(saved)) = read(StorageKey::BondInfo(0)).await.unwrap() else {
            panic!("the profile must keep a removal record");
        };
        assert!(saved.removed);
        let restored = ProfileManager::<{ super::TOTAL_BLE_PROFILES }>::new().await;
        assert!(restored.bond_info(0).is_none());
    });
}

/// A clear that names no profile targets the profile selected when the BLE task applies the
/// action, not the one selected when the key was pressed: a queued switch makes the key-time
/// selection stale.
#[test]
fn a_clear_naming_no_profile_uses_the_one_selected_at_apply_time() {
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};
    use crate::state::wait_for_connection_status;

    if super::TOTAL_BLE_PROFILES < 2 {
        return;
    }
    with_stalled_keyboard(&[bond(0, HOST_A), bond(1, HOST_B)], async {
        wait_for_connection_status(|s| s.selected_profile().state == BleState::Advertising).await;
        // The BLE task has a switch queued when the key's clear action lands.
        BLE_PROFILE_CHANNEL.send(BleProfileAction::Switch(1)).await;
        BLE_PROFILE_CHANNEL.send(BleProfileAction::ClearBond(None)).await;
        let status = wait_for_connection_status(|s| s.selected == 1 && !s.selected_profile().bonded).await;
        assert!(
            status.ble[0].bonded,
            "the clear action must not touch the profile it was not applied to"
        );
    });
}

#[test]
fn advertising_follows_the_profile_count_and_wakes_on_input() {
    use super::TOTAL_BLE_PROFILES;
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};
    use crate::state::wait_for_connection_status;

    with_stalled_keyboard(&[], async {
        wait_for_connection_status(|s| s.selected_profile().state == BleState::Advertising).await;
        for wake in 0..3 {
            MockDriver::get().advance(Duration::from_secs(300));
            wait_for_connection_status(|s| s.selected_profile().state == BleState::Inactive).await;
            match wake {
                0 => publish_event(KeyboardEvent::key(0, 0, true)),
                1 => publish_event(PointingEvent {
                    device_id: 0,
                    axes: [
                        AxisEvent {
                            typ: AxisValType::Rel,
                            axis: Axis::X,
                            value: 1,
                        },
                        AxisEvent {
                            typ: AxisValType::Rel,
                            axis: Axis::Y,
                            value: 0,
                        },
                        AxisEvent {
                            typ: AxisValType::Rel,
                            axis: Axis::Z,
                            value: 0,
                        },
                    ],
                }),
                _ if TOTAL_BLE_PROFILES > 1 => BLE_PROFILE_CHANNEL.send(BleProfileAction::Switch(1)).await,
                _ => {
                    BLE_PROFILE_CHANNEL.send(BleProfileAction::ClearBond(Some(0))).await;
                    BLE_PROFILE_CHANNEL.send(BleProfileAction::Switch(0)).await;
                }
            }
            let resumed = wait_for_connection_status(|s| s.selected_profile().state == BleState::Advertising).await;
            assert_eq!(resumed.selected, u8::from(wake == 2 && TOTAL_BLE_PROFILES > 1));
        }
    });
}

#[test]
fn input_wakes_advertising_when_same_profile_switch_is_queued() {
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};
    use crate::state::{current_profile, wait_for_connection_status};

    with_stalled_keyboard(&[], async {
        wait_for_connection_status(|s| s.selected_profile().state == BleState::Advertising).await;
        MockDriver::get().advance(Duration::from_secs(300));
        wait_for_connection_status(|s| s.selected_profile().state == BleState::Inactive).await;
        publish_event(KeyboardEvent::key(0, 0, true));
        BLE_PROFILE_CHANNEL
            .try_send(BleProfileAction::Switch(current_profile()))
            .unwrap();
        embassy_time::with_timeout(
            Duration::from_millis(10),
            wait_for_connection_status(|s| s.selected_profile().state == BleState::Advertising),
        )
        .await
        .expect("queued profile action must not discard the input that wakes advertising");
    });
}

#[test]
fn restarted_advertising_keeps_its_window() {
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};
    use crate::state::{current_profile, wait_for_connection_status};

    with_stalled_keyboard(&[], async {
        wait_for_connection_status(|s| s.selected_profile().state == BleState::Advertising).await;
        MockDriver::get().advance(Duration::from_secs(150));
        // A same-profile switch restarts advertising, as a rejected connection does.
        BLE_PROFILE_CHANNEL
            .send(BleProfileAction::Switch(current_profile()))
            .await;
        embassy_time::Timer::after_millis(1).await;
        MockDriver::get().advance(Duration::from_secs(150));
        embassy_time::with_timeout(
            Duration::from_millis(10),
            wait_for_connection_status(|s| s.selected_profile().state == BleState::Inactive),
        )
        .await
        .expect("restarting advertising must not extend its window");
    });
}

const HOST_A: [u8; 6] = [0xA1, 0, 0, 0, 0, 0xC1];
const HOST_B: [u8; 6] = [0xB2, 0, 0, 0, 0, 0xC2];

/// A stored bond with the host at random address `peer`.
fn bond(profile: u8, peer: [u8; 6]) -> ProfileInfo {
    let mut bond = ProfileInfo {
        profile,
        ..Default::default()
    };
    bond.info.identity.addr = trouble_host::prelude::Address::random(peer);
    bond.info.security_level = trouble_host::prelude::SecurityLevel::Encrypted;
    bond
}

/// Wait until advertising has started more than `starts` times.
async fn advertising(hci: &FakeController, starts: usize) {
    while hci.advertising_starts() <= starts {
        embassy_time::Timer::after_millis(1).await;
    }
}

/// Connect the bonded `peer` on `handle` and wait until it carries input.
async fn reconnect(hci: &FakeController, handle: u16, peer: [u8; 6]) {
    advertising(hci, 0).await;
    hci.connect(handle, peer);
    hci.encrypt(handle);
    crate::state::wait_for_connection_status(|s| s.selected_profile().state == BleState::Connected).await;
}

fn set_central_level(level: Option<u8>) {
    let status = BatteryStatus::Available {
        charge_state: ChargeState::Discharging,
        level,
    };
    crate::input_device::battery::BATTERY_STATUS.lock(|cache| cache.set(status));
    publish_event(crate::event::BatteryStatusEvent(status));
}

fn with_battery_notifications(test: impl AsyncFnOnce(&FakeController, u16)) {
    let hci = FakeController::default();
    let battery = crate::config::BleBatteryConfig { enabled: true };
    with_battery_config(hci.clone(), &[bond(0, HOST_A)], battery, async {
        set_central_level(Some(80));
        reconnect(&hci, 1, HOST_A).await;
        let (level, _) = hci.read_u8_by_type(1, 1, characteristic::BATTERY_LEVEL.into()).await[0];
        hci.set_notifications(1, level, true).await;
        test(&hci, level).await;
    });
}

#[test]
fn initial_battery_notification_retries_after_packet_exhaustion() {
    use trouble_host::prelude::{DefaultPacketPool, PacketPool};

    with_battery_notifications(async |hci, level| {
        let packets: Vec<_> = core::iter::from_fn(DefaultPacketPool::allocate).collect();
        MockDriver::get().advance(Duration::from_secs(2));
        Timer::after_millis(10).await;
        assert!(hci.notifications(1, level).is_empty());
        drop(packets);
        MockDriver::get().advance(Duration::from_secs(2));
        Timer::after_millis(10).await;
        assert_eq!(hci.notifications(1, level), [[80]]);
    });
}

#[test]
fn initial_battery_notification_stops_retrying_after_deadline() {
    use trouble_host::prelude::{DefaultPacketPool, PacketPool};

    with_battery_notifications(async |hci, level| {
        let packets: Vec<_> = core::iter::from_fn(DefaultPacketPool::allocate).collect();
        for _ in 0..16 {
            MockDriver::get().advance(Duration::from_secs(2));
            Timer::after_millis(1).await;
        }
        drop(packets);
        MockDriver::get().advance(Duration::from_secs(3));
        Timer::after_millis(10).await;
        assert!(hci.notifications(1, level).is_empty());
        set_central_level(Some(79));
        Timer::after_millis(10).await;
        assert_eq!(hci.notifications(1, level), [[79]]);
    });
}

#[test]
fn idle_battery_change_survives_stale_cccd_activity_until_keypress() {
    use rmk_types::action::KeyAction;

    use crate::config::{BehaviorConfig, PositionalConfig};
    use crate::keyboard::Keyboard;
    use crate::keymap::{KeyMap, KeymapData};

    with_battery_notifications(async |hci, level| {
        MockDriver::get().advance(Duration::from_secs(2));
        Timer::after_millis(10).await;
        assert_eq!(hci.notifications(1, level), [[80]]);
        MockDriver::get().advance(Duration::from_secs(90));
        set_central_level(Some(79));
        Timer::after_millis(10).await;
        assert_eq!(hci.notifications(1, level), [[80]]);

        let mut behavior = BehaviorConfig::default();
        let positional: PositionalConfig<1, 1> = PositionalConfig::default();
        let mut data: KeymapData<1, 1, 1, 0> = KeymapData::new([[[KeyAction::No]]]);
        let keymap = KeyMap::new(&mut data, &mut behavior, &positional).await;
        Keyboard::new(&keymap)
            .process_inner(KeyboardEvent::key(0, 0, true))
            .await;
        Timer::after_millis(10).await;
        assert_eq!(hci.notifications(1, level), [[80], [79]]);
    });
}

#[test]
fn sleeping_battery_reads_stay_current_and_only_latest_level_is_notified_on_wake() {
    use core::sync::atomic::Ordering;

    with_battery_notifications(async |hci, level| {
        #[cfg(feature = "split")]
        let peripheral = if let Some(&id) = crate::SPLIT_BATTERY_PERIPHERAL_IDS.first()
            && matches!(
                crate::BATTERY_BLE_DESCRIPTIONS.get(1),
                Some((
                    rmk_types::battery::BleBatteryId::Left | rmk_types::battery::BleBatteryId::Right,
                    _
                ))
            ) {
            let (handle, _) = hci
                .read_u8_by_type(1, level + 1, characteristic::BATTERY_LEVEL.into())
                .await[0];
            hci.set_notifications(1, handle, true).await;
            Some((id, handle))
        } else {
            None
        };
        crate::state::SLEEPING_STATE.store(true, Ordering::Release);
        MockDriver::get().advance(Duration::from_secs(2));
        Timer::after_millis(10).await;
        MockDriver::get().advance(Duration::from_secs(35));
        let [lo, hi] = level.to_le_bytes();
        for percent in [79, 78] {
            set_central_level(Some(percent));
            assert_eq!(hci.att_exchange(1, &[0x0a, lo, hi], 0x0b).await, [percent]);
            assert!(hci.notifications(1, level).is_empty());
            #[cfg(feature = "split")]
            if let Some((id, handle)) = peripheral {
                crate::state::set_peripheral_battery(
                    id,
                    BatteryStatus::Available {
                        charge_state: ChargeState::Discharging,
                        level: Some(percent - 10),
                    },
                );
                let [lo, hi] = handle.to_le_bytes();
                assert_eq!(hci.att_exchange(1, &[0x0a, lo, hi], 0x0b).await, [percent - 10]);
                assert!(hci.notifications(1, handle).is_empty());
            }
        }
        crate::state::SLEEPING_STATE.store(false, Ordering::Release);
        crate::sleep::report_activity();
        Timer::after_millis(10).await;
        assert_eq!(hci.notifications(1, level), [[78]]);
        #[cfg(feature = "split")]
        if let Some((_, handle)) = peripheral {
            assert_eq!(hci.notifications(1, handle), [[68]]);
        }
    });
}

#[test]
fn battery_reads_are_current_with_central_notifications_disabled() {
    let hci = FakeController::default();
    with_keyboard(hci.clone(), &[bond(0, HOST_A)], async {
        set_central_level(Some(73));
        reconnect(&hci, 1, HOST_A).await;
        // Unplugging clears the processor's estimate until the next ADC sample.
        set_central_level(None);
        Timer::after_millis(10).await;
        let (level, percent) = hci.read_u8_by_type(1, 1, characteristic::BATTERY_LEVEL.into()).await[0];
        assert_eq!(percent, 73);
        let [lo, hi] = level.to_le_bytes();
        hci.set_notifications(1, level, true).await;
        set_central_level(Some(72));
        assert_eq!(hci.att_exchange(1, &[0x0a, lo, hi], 0x0b).await, [72]);
        // A custom fuel gauge can publish percentages without using the ADC processor.
        publish_event(crate::event::BatteryStatusEvent(BatteryStatus::Available {
            charge_state: ChargeState::Discharging,
            level: Some(67),
        }));
        assert_eq!(hci.att_exchange(1, &[0x0a, lo, hi], 0x0b).await, [67]);
        assert_eq!(
            hci.read_u8_by_type(1, 1, characteristic::BATTERY_LEVEL.into()).await[0].1,
            67
        );
        assert!(hci.notifications(1, level).is_empty());
    });
}

#[test]
fn a_bonded_host_reconnects_with_its_stored_bond() {
    let hci = FakeController::default();
    with_keyboard(hci.clone(), &[bond(0, HOST_A)], reconnect(&hci, 1, HOST_A));
}

#[test]
fn switching_away_keeps_an_encrypted_link_only_with_a_spare_link() {
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};

    let hci = FakeController::default();
    with_keyboard(hci.clone(), &[bond(0, HOST_A), bond(1, HOST_B)], async {
        reconnect(&hci, 1, HOST_A).await;
        BLE_PROFILE_CHANNEL.send(BleProfileAction::Switch(1)).await;
        // Profile 1 advertises once profile 0's link is kept or gone.
        advertising(&hci, 1).await;
        let kept = crate::NUM_HOST_LINKS > 1;
        let status = crate::state::current_connection_status();
        assert_eq!(status.ble[0].state == BleState::Connected, kept);
        assert_eq!(hci.sent::<bt_hci::cmd::link_control::Disconnect>().is_empty(), kept);
    });
}

#[test]
fn a_switch_drops_the_link_it_leaves_when_every_link_is_taken() {
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};

    const LINKS: usize = crate::NUM_HOST_LINKS;
    // Needs a profile without a link once every link is taken: build with an `ext_adv` feature set
    // and a KEYBOARD_TOML_PATH whose `[ble] max_connections` is at least 2 and below the profile count.
    if LINKS < 2 || super::TOTAL_BLE_PROFILES <= LINKS {
        return;
    }
    let peer = |profile: u8| [0xA0 + profile, 0, 0, 0, 0, 0xC0];
    let bonds: Vec<_> = (0..LINKS as u8).map(|profile| bond(profile, peer(profile))).collect();
    let hci = FakeController::default();
    with_keyboard(hci.clone(), &bonds, async {
        for profile in 0..LINKS as u8 {
            if profile > 0 {
                BLE_PROFILE_CHANNEL.send(BleProfileAction::Switch(profile)).await;
            }
            advertising(&hci, profile.into()).await;
            hci.connect(u16::from(profile) + 1, peer(profile));
            hci.encrypt(u16::from(profile) + 1);
            crate::state::wait_for_connection_status(|s| s.ble[usize::from(profile)].state == BleState::Connected)
                .await;
        }
        BLE_PROFILE_CHANNEL.send(BleProfileAction::Switch(LINKS as u8)).await;
        embassy_time::with_timeout(Duration::from_millis(100), advertising(&hci, LINKS))
            .await
            .expect("the new profile must get the slot of the link it replaces");
        assert_eq!(hci.sent::<bt_hci::cmd::link_control::Disconnect>().len(), 1);
        let status = crate::state::current_connection_status();
        assert_eq!(status.ble[LINKS - 1].state, BleState::Inactive);
        assert!(
            status.ble[..LINKS - 1]
                .iter()
                .all(|ble| ble.state == BleState::Connected)
        );
    });
}

#[test]
fn disconnecting_the_selected_link_waits_for_a_new_host() {
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};

    let hci = FakeController::default();
    with_keyboard(hci.clone(), &[bond(0, HOST_A)], async {
        reconnect(&hci, 1, HOST_A).await;
        // Past the first advertising period, so disconnecting must open a new one.
        MockDriver::get().advance(Duration::from_secs(400));
        BLE_PROFILE_CHANNEL.send(BleProfileAction::Disconnect(0)).await;
        advertising(&hci, 1).await;
        assert_eq!(hci.sent::<bt_hci::cmd::link_control::Disconnect>().len(), 1);
        embassy_time::Timer::after_millis(10).await;
        // The old bond is hidden, so the old host cannot take the profile back.
        assert_eq!(
            current_ble_status(),
            BleStatus {
                state: BleState::Advertising,
                bonded: false
            }
        );
    });
}

#[cfg(not(feature = "ext_adv"))]
#[test]
fn a_host_bonded_to_another_profile_is_refused() {
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};

    let hci = FakeController::default();
    with_keyboard(hci.clone(), &[bond(0, HOST_A), bond(1, HOST_B)], async {
        advertising(&hci, 0).await;
        BLE_PROFILE_CHANNEL.send(BleProfileAction::Switch(1)).await;
        advertising(&hci, 1).await;
        // Without `ext_adv` profile 1 shares profile 0's address, so host A reconnects to it on its own.
        hci.connect(1, HOST_A);
        embassy_time::with_timeout(Duration::from_millis(100), advertising(&hci, 2))
            .await
            .expect("profile 1 must turn host A away and keep advertising for host B");
        assert_eq!(hci.sent::<bt_hci::cmd::link_control::Disconnect>().len(), 1);
        assert!(crate::state::current_connection_status().ble[1].bonded);
    });
}

#[cfg(feature = "ext_adv")]
#[test]
fn a_host_can_connect_to_another_profile_with_a_distinct_address() {
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};

    let hci = FakeController::default();
    with_keyboard(hci.clone(), &[bond(0, HOST_A)], async {
        advertising(&hci, 0).await;
        BLE_PROFILE_CHANNEL.send(BleProfileAction::Switch(1)).await;
        advertising(&hci, 1).await;
        hci.connect(1, HOST_A);
        embassy_time::Timer::after_millis(10).await;
        assert!(hci.sent::<bt_hci::cmd::link_control::Disconnect>().is_empty());
        assert!(crate::state::current_connection_status().ble[0].bonded);

        BLE_PROFILE_CHANNEL.send(BleProfileAction::Disconnect(1)).await;
        embassy_time::with_timeout(Duration::from_millis(100), advertising(&hci, 2))
            .await
            .expect("the accepted link must belong to profile 1");
        assert_eq!(hci.sent::<bt_hci::cmd::link_control::Disconnect>().len(), 1);
    });
}

#[test]
fn losing_an_encrypted_link_opens_a_new_advertising_period() {
    let hci = FakeController::default();
    with_keyboard(hci.clone(), &[bond(0, HOST_A)], async {
        reconnect(&hci, 1, HOST_A).await;
        MockDriver::get().advance(Duration::from_secs(200));
        hci.drop_link(1);
        advertising(&hci, 1).await;
        // Past the end of the first period, the new one still advertises.
        MockDriver::get().advance(Duration::from_secs(150));
        embassy_time::Timer::after_millis(1).await;
        assert_eq!(current_ble_status().state, BleState::Advertising);
    });
}

#[test]
fn bonded_advertising_starts_fast_then_slows_within_its_period() {
    let hci = FakeController::default();
    with_keyboard(hci.clone(), &[bond(0, HOST_A)], async {
        advertising(&hci, 0).await;
        MockDriver::get().advance(Duration::from_secs(31));
        advertising(&hci, 1).await;
        // In 0.625 ms units: 50 ms, then 200 ms.
        assert_eq!(hci.advertising_intervals(), [80, 320]);
        MockDriver::get().advance(Duration::from_secs(270));
        embassy_time::with_timeout(
            Duration::from_millis(10),
            crate::state::wait_for_connection_status(|s| s.selected_profile().state == BleState::Inactive),
        )
        .await
        .expect("slow advertising must end with its period");
    });
}

#[test]
fn re_pairing_advertises_fast_then_slow() {
    use crate::channel::{BLE_PROFILE_CHANNEL, BleProfileAction};

    let hci = FakeController::default();
    with_keyboard(hci.clone(), &[bond(0, HOST_A)], async {
        advertising(&hci, 0).await;
        BLE_PROFILE_CHANNEL.send(BleProfileAction::Disconnect(0)).await;
        advertising(&hci, 1).await;
        // In 0.625 ms units: 50 ms for the bonded host, then 50 ms for a new one.
        assert_eq!(hci.advertising_intervals(), [80, 80]);
        MockDriver::get().advance(Duration::from_secs(31));
        advertising(&hci, 2).await;
        assert_eq!(hci.advertising_intervals(), [80, 80, 320]);
    });
}
