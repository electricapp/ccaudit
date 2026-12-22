// On-disk cache format.
//
// One file per provider (`claude-code.db`, `codex.db`): fixed-size
// records, then string pools. It is mapped and its bytes cast to typed
// slices, so a warm run deserializes nothing but the names.
//
//   Header
//   SessionEntry × num_sessions   by (started_ts, path_hash)
//   LineEntry    × num_lines      one per API call, session by session
//   UsageRow     × num_usage      what every report sums
//   ModelRate    × num_models     by model id
//   models, projects              u32 length, then utf8, each
//   strings                       u32 length, then the bytes
//
// `LineEntry` is what an incremental rebuild needs: the calls as logged,
// with their message ids. `UsageRow` is derived from it by dropping
// duplicates and folding to quarter hours. Timestamps are unix seconds,
// named `*_ts`.

use crate::source::{Rate, Resume};
use crate::usage::{Pricing, Tokens};
use bytemuck::{Pod, Zeroable};

pub const MAGIC: u32 = 0x4343_5547; // "CCUG"
/// Bump on any change to the records below or to what a build writes in
/// them; a mismatch forces one full rebuild.
pub const VERSION: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct Header {
    pub magic: u32,
    pub version: u32,
    pub num_sessions: u32,
    pub num_lines: u32,
    pub num_usage: u32,
    pub num_models: u32,
    pub num_projects: u32,
    pub(super) _pad: u32,
    /// [`crate::source::prices::fingerprint`] of the tables `ModelRate`s
    /// were resolved from.
    pub prices: u64,
}

/// `started_ts` of a session with no timestamps.
pub const NO_TS: i64 = i64::MIN;
/// `model_id` of a call that names no model.
pub const NO_MODEL: u16 = u16::MAX;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct SessionEntry {
    pub path_hash: u64,
    pub mtime: u64,
    pub size: u64,
    pub started_ts: i64,
    pub line_start: u32,
    pub line_count: u32,
    /// Working directory, as a range of the strings pool; empty when the
    /// log records none.
    pub cwd_start: u32,
    pub cwd_len: u32,
    /// The session's first model, for calls that name none.
    pub model_id: u16,
    pub project_id: u16,
    pub(super) _pad: u32,
    /// [`Resume`], with offset 0 for "can't resume".
    pub resume_offset: u64,
    pub resume_tail_hash: u64,
}

impl SessionEntry {
    pub fn resume(&self) -> Option<Resume> {
        (self.resume_offset > 0).then_some(Resume {
            offset: self.resume_offset,
            tail_hash: self.resume_tail_hash,
        })
    }

    pub const fn lines(&self) -> std::ops::Range<usize> {
        self.line_start as usize..self.line_start as usize + self.line_count as usize
    }
}

/// One API call. Token counts are u32: a single call is far below 4.3B.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct LineEntry {
    /// Hash of the message id, 0 when the log gives none.
    pub msg_id_hash: u64,
    pub ts: i64,
    pub input: u32,
    pub output: u32,
    pub cache_read: u32,
    pub cache_write: u32,
    pub cache_write_1h: u32,
    pub model_id: u16,
    pub(super) _pad: u16,
}

impl LineEntry {
    pub fn tokens(&self) -> Tokens {
        Tokens {
            input: u64::from(self.input),
            output: u64::from(self.output),
            cache_write: u64::from(self.cache_write),
            cache_write_1h: u64::from(self.cache_write_1h),
            cache_read: u64::from(self.cache_read),
        }
    }
}

/// Seconds per [`UsageRow::slot`]. Every UTC offset in use is a multiple
/// of 15 minutes, so a slot falls inside one hour, day and 5-hour block
/// of every timezone, and one table serves them all.
pub const SLOT_SECS: i64 = 900;

/// The calls one session made to one model in one quarter hour.
///
/// Each message counts once, in the earliest session that holds a copy,
/// and models the provider skips are left out: a sum over any set of rows
/// is a correct total. Rows are grouped by session, in session order.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct UsageRow {
    pub session: u32,
    /// Unix seconds / [`SLOT_SECS`].
    pub slot: i32,
    pub model_id: u16,
    pub project_id: u16,
    pub calls: u32,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_write_1h: u64,
    pub last_ts: i64,
}

impl UsageRow {
    pub const fn start_ts(&self) -> i64 {
        self.slot as i64 * SLOT_SECS
    }

    pub const fn tokens(&self) -> Tokens {
        Tokens {
            input: self.input,
            output: self.output,
            cache_write: self.cache_write,
            cache_write_1h: self.cache_write_1h,
            cache_read: self.cache_read,
        }
    }
}

/// One model's [`Rate`].
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct ModelRate {
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_write_1h: f64,
    pub cache_read: f64,
    kind: u64,
}

const PRICED: u64 = 0;
const UNPRICED: u64 = 1;
const SKIPPED: u64 = 2;

impl From<Rate> for ModelRate {
    fn from(rate: Rate) -> Self {
        let (p, kind) = match rate {
            Rate::Priced(p) => (p, PRICED),
            Rate::Unpriced => (Pricing::default(), UNPRICED),
            Rate::Skipped => (Pricing::default(), SKIPPED),
        };
        Self {
            input: p.input,
            output: p.output,
            cache_write: p.cache_write,
            cache_write_1h: p.cache_write_1h,
            cache_read: p.cache_read,
            kind,
        }
    }
}

impl From<ModelRate> for Rate {
    fn from(r: ModelRate) -> Self {
        match r.kind {
            PRICED => Self::Priced(Pricing {
                input: r.input,
                output: r.output,
                cache_write: r.cache_write,
                cache_write_1h: r.cache_write_1h,
                cache_read: r.cache_read,
            }),
            SKIPPED => Self::Skipped,
            _ => Self::Unpriced,
        }
    }
}

// A size that drifts is a different format: bump `VERSION`.
const _: () = {
    assert!(size_of::<Header>() == 40);
    assert!(size_of::<SessionEntry>() == 72);
    assert!(size_of::<LineEntry>() == 40);
    assert!(size_of::<UsageRow>() == 64);
    assert!(size_of::<ModelRate>() == 48);
};
