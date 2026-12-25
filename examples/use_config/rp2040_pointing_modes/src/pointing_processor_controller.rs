use rmk::event::{ActiveLayerEvent, PointingProcessorEvent, publish_event};
use rmk::input_device::pointing::PointingMode;
use rmk::macros::processor;
use rmk::types::keycode::HidKeyCode;

#[processor(subscribe = [ActiveLayerEvent])]
pub struct PointingProcessorController;

impl PointingProcessorController {
    pub fn new() -> Self {
        Self
    }

    async fn on_active_layer_event(&mut self, event: ActiveLayerEvent) {
        match event.0 {
            0 => {
                publish_event(PointingProcessorEvent {
                    device_id: 255,
                    mode: PointingMode::Cursor(rmk::input_device::pointing::CursorConfig::default()),
                });
            }
            1 => {
                publish_event(PointingProcessorEvent {
                    device_id: 255,
                    mode: PointingMode::Sniper(rmk::input_device::pointing::SniperConfig {
                        multiplier: 1,
                        divisor: 8,
                        invert_x: false,
                        invert_y: false,
                    }),
                });
            }
            2 => {
                publish_event(PointingProcessorEvent {
                    device_id: 255,
                    mode: PointingMode::Scroll(rmk::input_device::pointing::ScrollConfig {
                        wheel: rmk::input_device::pointing::ScrollAxis {
                            multiplier: 1,
                            divisor: 16,
                            invert: false,
                        },
                        pan: rmk::input_device::pointing::ScrollAxis {
                            multiplier: 1,
                            divisor: 16,
                            invert: false,
                        },
                    }),
                });
            }
            3 => {
                publish_event(PointingProcessorEvent {
                    device_id: 255,
                    mode: PointingMode::Caret(rmk::input_device::pointing::CaretConfig {
                        disable_x: false,
                        disable_y: false,
                        invert_x: false,
                        invert_y: false,
                        threshold: 100,
                        keycode_up: HidKeyCode::Up,
                        keycode_down: HidKeyCode::Down,
                        keycode_left: HidKeyCode::Left,
                        keycode_right: HidKeyCode::Right,
                    }),
                });
            }
            _ => {}
        }
    }
}
