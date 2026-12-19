//! A reader's cursor over one event stream: duplicate, gap and rewind detection.
//!
//! Notifications are re-fetch hints and transports may redeliver, so a reader
//! never trusts delivery order. It admits positions one at a time: a position at
//! or before its cursor is a duplicate and is dropped, the next position is new,
//! anything further is a gap. A head behind the cursor means the stream it was
//! following is not the one it is talking to now (a stale cursor on reconnect).

use continuum_ports::Version;
use std::fmt;

/// Why a delivery was refused. The cursor did not move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowError {
    /// `found` arrived but `expected` was next: re-read from the cursor.
    Gap { expected: Version, found: Version },
    /// The stream's head is behind the cursor: this cursor belongs to other history.
    Rewound {
        cursor: Version,
        head: Option<Version>,
    },
}

impl fmt::Display for FollowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gap { expected, found } => write!(f, "gap: expected {expected}, got {found}"),
            Self::Rewound { cursor, head } => {
                write!(f, "head {head:?} is behind cursor {cursor}")
            }
        }
    }
}

impl std::error::Error for FollowError {}

/// The last position a reader has applied; `None` before the first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Follower {
    cursor: Option<Version>,
}

impl Follower {
    /// Resume after `cursor` (`None`: from the start).
    pub fn new(cursor: Option<Version>) -> Self {
        Self { cursor }
    }

    pub fn cursor(&self) -> Option<Version> {
        self.cursor
    }

    /// The position that must come next.
    pub fn expected(&self) -> Option<Version> {
        match self.cursor {
            None => Some(Version::FIRST),
            Some(v) => v.next(),
        }
    }

    /// `Ok(true)` and advance for the next position, `Ok(false)` for a
    /// duplicate, [`FollowError::Gap`] for a position past the next.
    pub fn admit(&mut self, position: Version) -> Result<bool, FollowError> {
        if self.cursor.is_some_and(|c| position <= c) {
            return Ok(false);
        }
        let expected = self.expected().ok_or(FollowError::Gap {
            expected: position,
            found: position,
        })?;
        if position != expected {
            return Err(FollowError::Gap {
                expected,
                found: position,
            });
        }
        self.cursor = Some(position);
        Ok(true)
    }

    /// [`FollowError::Rewound`] if `head` is behind the cursor.
    pub fn check_head(&self, head: Option<Version>) -> Result<(), FollowError> {
        match self.cursor {
            Some(cursor) if head.is_none_or(|h| h < cursor) => {
                Err(FollowError::Rewound { cursor, head })
            }
            _ => Ok(()),
        }
    }

    /// Jump to `head` after recovering state from a snapshot.
    pub fn reset(&mut self, head: Option<Version>) {
        self.cursor = head;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(n: u64) -> Version {
        Version::new(n).expect("nonzero")
    }

    #[test]
    fn admits_in_order_and_drops_duplicates() {
        let mut f = Follower::new(None);
        assert_eq!(f.admit(v(1)), Ok(true));
        assert_eq!(f.admit(v(2)), Ok(true));
        assert_eq!(f.admit(v(1)), Ok(false));
        assert_eq!(f.admit(v(2)), Ok(false));
        assert_eq!(f.cursor(), Some(v(2)));
    }

    #[test]
    fn refuses_gaps_without_moving() {
        let mut f = Follower::new(Some(v(3)));
        assert_eq!(
            f.admit(v(5)),
            Err(FollowError::Gap {
                expected: v(4),
                found: v(5)
            })
        );
        assert_eq!(f.cursor(), Some(v(3)));
        assert_eq!(f.admit(v(4)), Ok(true));
    }

    #[test]
    fn a_head_behind_the_cursor_is_a_rewind() {
        let f = Follower::new(Some(v(3)));
        assert!(f.check_head(Some(v(3))).is_ok());
        assert!(f.check_head(Some(v(9))).is_ok());
        assert_eq!(
            f.check_head(Some(v(2))),
            Err(FollowError::Rewound {
                cursor: v(3),
                head: Some(v(2))
            })
        );
        assert!(f.check_head(None).is_err());
        assert!(Follower::new(None).check_head(None).is_ok());
    }

    #[test]
    fn reset_jumps_to_a_snapshot_head() {
        let mut f = Follower::new(Some(v(1)));
        f.reset(Some(v(40)));
        assert_eq!(f.admit(v(41)), Ok(true));
    }
}
