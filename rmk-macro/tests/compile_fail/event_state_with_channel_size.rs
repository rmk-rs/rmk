use rmk_macro::event;

#[event(state, channel_size = 2)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InvalidStateEvent(pub u8);

fn main() {}
