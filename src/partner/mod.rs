// Partner mic: two RoomMic copies on one LAN swap raw mics so each can
// cancel the other person's direct voice.

pub mod jitter;
pub mod link;
pub mod protocol;

/// What the settings window shows about the partner link.
#[derive(Clone, Debug, PartialEq)]
pub enum PartnerState {
    NotPaired {
        found: Vec<(u64, String)>,
        asked_by: Option<(u64, String)>,
        /// This side asked that copy and waits for its accept.
        asking: Option<(u64, String)>,
    },
    Paired {
        name: String,
        online: bool,
    },
}
