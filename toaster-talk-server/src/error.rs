use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("room not found: {0}")]
    RoomNotFound(String),

    #[error(
        "muffin is not authentic: it was not baked by this server, has been altered, or was \
         signed by a key that has since been removed. Ask the operator for a new one"
    )]
    MuffinNotAuthentic,

    #[error("muffin is not valid yet: it becomes valid at {0}")]
    MuffinNotStarted(String),

    #[error("muffin has expired: it was valid until {0}")]
    MuffinExpired(String),

    #[error(
        "this muffin is burnt: the operator has banned it, and trying again will not help. Ask \
         the operator for another"
    )]
    MuffinBurnt,

    #[error("no burnt muffin has the fingerprint {0}")]
    NotBurnt(toaster_talk_common::muffin::Fingerprint),

    #[error("this muffin is for the seat '{seat}': omit member_name or pass exactly that name")]
    SeatNameMismatch { seat: String },

    #[error("a room muffin admits any name: pass the member_name you want to use")]
    MemberNameRequired,

    #[error(transparent)]
    InvalidDescription(#[from] toaster_talk_common::muffin::DescriptionError),

    #[error("muffin TTL {given_days} days exceeds configured maximum {max_days} days")]
    MuffinTtlExceeded { given_days: u64, max_days: u64 },

    #[error(
        "a muffin's TTL must be at least one day; leave it out for a muffin that never expires"
    )]
    MuffinTtlZero,

    #[error("the start time has already passed; leave it out for a muffin that starts now")]
    MuffinStartPassed,

    #[error(transparent)]
    MalformedMuffin(#[from] toaster_talk_common::muffin::MuffinError),

    #[error("a key rotation is unfinished: remove key {0} with `delkey` first")]
    RotationUnfinished(u8),

    #[error("no key {0} on the keyring")]
    KeyNotFound(u8),

    #[error(
        "key {0} is the one that signs and cannot be removed; add another with `addkey` first"
    )]
    KeySigns(u8),

    #[error("invalid or expired session token")]
    InvalidSessionToken,

    #[error("this session has been displaced by the holder of the seat's muffin; reconnect to obtain a new session")]
    Superseded,

    #[error("member name already in use in this room: {0}")]
    MemberNameTaken(String),

    #[error(
        "invalid room name '{0}': must be non-empty, ≤40 characters, and must not contain spaces, double-quote, or null bytes"
    )]
    InvalidRoomName(String),

    #[error("member not found in room: {0}")]
    MemberNotFound(String),

    #[error(
        "you are not connected to room '{0}'; you can only act on a room your session belongs to"
    )]
    NotConnectedToRoom(String),

    #[error("you have already joined room '{0}' with this session; each session may hold only one membership per room")]
    AlreadyJoinedRoom(String),

    #[error("you have not joined any room yet; call `join` before send/receive/members")]
    NotJoinedAnyRoom,

    #[error("invalid member name '{0}': must be 1–40 characters, [a-zA-Z0-9_-] only")]
    InvalidMemberName(String),

    #[error("message body is {size} bytes, exceeds maximum {max} bytes")]
    MessageTooLarge { size: usize, max: usize },

    #[error("room TTL {given_days} days exceeds configured maximum {max_days} days")]
    RoomTtlExceeded { given_days: u64, max_days: u64 },

    #[error(
        "seat '{member}' in room '{room}' is frozen for another {retry_after_secs}s: seat credential \
         contention detected (this seat was superseded repeatedly within a short window, which means \
         two live agents are probably sharing one seat muffin). The current holder keeps the seat. Do \
         not retry in a loop and do not join under a different name; surface this to the operator, \
         who can clear the freeze with `kckm`"
    )]
    SeatContention {
        room: String,
        member: String,
        retry_after_secs: u64,
    },

    // Reserved for future enforcement when send validates sender/recipient room membership
    #[allow(dead_code)]
    #[error(
        "cross-room messaging is not permitted; sender and recipient must be in the same room"
    )]
    CrossRoomMessage,

    /// `ADDRM` named a room that already exists. Creation never silently
    /// replaces a live room (that would empty its seats and reset its expiry);
    /// replacing one requires the explicit overwrite command (`ADDRM_FORCE`).
    #[error("room already exists: {0}")]
    RoomExists(String),

    #[error("room limit reached: server is at maximum capacity ({max} rooms)")]
    RoomLimitReached { max: usize },

    #[error("room '{0}' has expired and is no longer accessible")]
    RoomExpired(String),

    #[error("inbox full: member '{0}' has reached the maximum inbox size")]
    InboxFull(String),

    #[error("recipient '{0}' was evicted during the send; message not delivered")]
    RecipientEvicted(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error(
        "the room store was written by ToasterTalk 1, which kept room and seat tokens in it. \
         Upgrade the file by hand, following \"Upgrading from version 1\" in the README, then \
         start the server again. The file has not been changed"
    )]
    OldRoomStore,

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("internal error: {0}")]
    Internal(String),
}

impl From<serde_yml::Error> for Error {
    fn from(e: serde_yml::Error) -> Self {
        Self::Serialization(e.to_string())
    }
}

impl From<toml::de::Error> for Error {
    fn from(e: toml::de::Error) -> Self {
        Self::Config(e.to_string())
    }
}
