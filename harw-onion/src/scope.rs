//! Local circuit isolation vocabulary, independent of application domains.

use crate::OnionError;
use std::fmt;

/// A bounded local isolation label. Not a credential, remote identity or
/// authorization. Callers must derive it from their trusted local policy.
/// Labels are never included in Debug output.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct IsolationScope([u8; 32]);

impl IsolationScope {
    /// Compatibility group for existing session connections.
    pub const SESSION: Self = Self([0; 32]);
    /// Compatibility group for existing dedicated file connections.
    pub const FILES: Self = Self([1; 32]);
    /// Compatibility group for existing dedicated terminal connections.
    pub const TERMINAL: Self = Self([2; 32]);
    /// Dedicated group for human noninteractive command connections.
    pub const OPERATOR_COMMAND: Self = Self([3; 32]);
    /// Dedicated group for DoD application channels.
    pub const DOD: Self = Self([4; 32]);
    /// Dedicated group for persistent Assistant presentation.
    pub const ASSISTANT: Self = Self([5; 32]);
    /// Files circuit groups one transfer visit may use, counted from lane 0.
    pub const FILES_LANES: u8 = 3;

    /// Circuit group of one Files lane. Lane 0 is the compatibility group
    /// [`Self::FILES`]; an unknown lane is refused, never mapped to another one.
    pub fn files_lane(lane: u8) -> Result<Self, OnionError> {
        match lane {
            0 => Ok(Self::FILES),
            1 => Self::from_label(b"harw.client.files.lane.1"),
            2 => Self::from_label(b"harw.client.files.lane.2"),
            _ => Err(OnionError::Config("invalid files lane".into())),
        }
    }

    /// Derive an application-specific group from a local canonical scope.
    /// Domain-separate the caller's label before supplying it; this does not
    /// turn an untrusted label into authority.
    pub fn from_label(label: &[u8]) -> Result<Self, OnionError> {
        if label.is_empty() || label.len() > 1024 {
            return Err(OnionError::Config("invalid isolation label length".into()));
        }
        let mut ctx = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
        ctx.update(b"harw.onion.isolation/v1\0");
        ctx.update(label);
        let mut bytes = [0; 32];
        bytes.copy_from_slice(ctx.finish().as_ref());
        // Keep the compatibility values outside the custom namespace.
        if [
            Self::SESSION,
            Self::FILES,
            Self::TERMINAL,
            Self::OPERATOR_COMMAND,
            Self::DOD,
            Self::ASSISTANT,
        ]
        .contains(&Self(bytes))
        {
            return Err(OnionError::Config("reserved isolation label".into()));
        }
        Ok(Self(bytes))
    }
}

impl fmt::Debug for IsolationScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IsolationScope(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_redacted_and_deterministic() -> Result<(), OnionError> {
        let a = IsolationScope::from_label(b"agent:peer-a")?;
        assert_eq!(a, IsolationScope::from_label(b"agent:peer-a")?);
        assert_ne!(a, IsolationScope::from_label(b"agent:peer-b")?);
        assert_ne!(a, IsolationScope::SESSION);
        assert_ne!(a, IsolationScope::FILES);
        assert_eq!(format!("{a:?}"), "IsolationScope(..)");
        assert!(IsolationScope::from_label(b"").is_err());
        assert!(IsolationScope::from_label(&[0; 1025]).is_err());
        Ok(())
    }

    #[test]
    fn files_lanes_are_separate_and_lane_zero_keeps_the_files_group() -> Result<(), OnionError> {
        assert_eq!(IsolationScope::files_lane(0)?, IsolationScope::FILES);
        let mut groups = vec![
            IsolationScope::SESSION,
            IsolationScope::TERMINAL,
            IsolationScope::OPERATOR_COMMAND,
            IsolationScope::DOD,
            IsolationScope::ASSISTANT,
        ];
        for lane in 0..IsolationScope::FILES_LANES {
            let group = IsolationScope::files_lane(lane)?;
            assert_eq!(group, IsolationScope::files_lane(lane)?);
            assert!(!groups.contains(&group), "lane {lane} shares a group");
            groups.push(group);
        }
        assert!(IsolationScope::files_lane(IsolationScope::FILES_LANES).is_err());
        assert!(IsolationScope::files_lane(u8::MAX).is_err());
        Ok(())
    }
}
