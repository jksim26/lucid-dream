//! What type of agent each agent is.
//!
//! A `personal` agent looks after the user's life as well as their work, so
//! it is given what is kept in `personal/`. A `work` agent is not: it is
//! there for a task, and a fact about the user's studies, health or money
//! would only turn up where nobody asked for it. Nothing else in the program,
//! the instructions or the dream prompt names an agent; they go by type.
//!
//! An agent is `work` until the user says otherwise, on the machine that
//! holds the memory. So one that is new, or signs in under a new name, sees
//! nothing personal by accident.
//!
//! The list is `.lucid/personal-agents`, one agent name per line, outside git.

use std::path::{Path, PathBuf};

use crate::trust;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Work,
    Personal,
}

impl Kind {
    pub fn parse(name: &str) -> Result<Kind, String> {
        match name {
            "work" => Ok(Kind::Work),
            "personal" => Ok(Kind::Personal),
            other => Err(format!("a type is work or personal, not {other:?}")),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Work => "work",
            Kind::Personal => "personal",
        }
    }
}

fn path(root: &Path) -> PathBuf {
    root.join(".lucid").join("personal-agents")
}

pub fn of(root: &Path, agent: &str) -> Kind {
    if personal(root).iter().any(|name| name == agent) {
        Kind::Personal
    } else {
        Kind::Work
    }
}

/// The agents that are of the personal type.
pub fn personal(root: &Path) -> Vec<String> {
    trust::load(&path(root))
}

pub fn set(root: &Path, agent: &str, kind: Kind) -> Result<(), String> {
    match kind {
        Kind::Personal => trust::add(&path(root), agent),
        Kind::Work => trust::remove(&path(root), agent).map(|_| ()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::Temp;

    #[test]
    fn an_agent_is_a_work_agent_until_the_user_says_otherwise() {
        let t = Temp::new();
        assert_eq!(of(&t.0, "newcomer"), Kind::Work);
        set(&t.0, "assistant", Kind::Personal).unwrap();
        assert_eq!(of(&t.0, "assistant"), Kind::Personal);
        assert_eq!(of(&t.0, "newcomer"), Kind::Work);
        // Being personal is not being a trusted messenger.
        assert!(trust::load(&trust::path(&t.0)).is_empty());
        set(&t.0, "assistant", Kind::Work).unwrap();
        assert_eq!(of(&t.0, "assistant"), Kind::Work);
        assert!(set(&t.0, "all", Kind::Personal).is_err());
        assert!(Kind::parse("friend").is_err());
    }
}
