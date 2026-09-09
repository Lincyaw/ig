//! Enrollment - one-time tokens minted by the operator, and pinned peers.
//!
//! `ig invite --label <name>` mints a token (and `ig peer token` mints a bare
//! one); a peer presents it on first connect. A valid claim pins the peer's key
//! under that label, hands the daemon whatever the token promised, and
//! consumes the token. Pins persist across restarts.

use anyhow::{Context, Result};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a minted token stays claimable
pub const TOKEN_TTL: Duration = Duration::from_secs(5 * 60);

struct PendingToken {
    label: String,
    /// Ports to grant the peer that claims it, and whether it may exec. An
    /// invite carries these so the operator can say, in one command, both who
    /// may come in and what they get -- instead of minting, waiting for the
    /// peer to appear, and only then being able to name it in a grant.
    ports: Vec<u16>,
    exec: Option<Vec<String>>,
    expires: Instant,
}

/// What a claimed token was minted with.
#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    pub label: String,
    pub ports: Vec<u16>,
    pub exec: Option<Vec<String>>,
}

/// One-time enrollment tokens, in-memory (a daemon restart voids them)
#[derive(Default)]
pub struct Tokens {
    pending: Mutex<HashMap<String, PendingToken>>,
}

impl Tokens {
    pub fn mint(&self, label: String, ports: Vec<u16>, exec: Option<Vec<String>>) -> String {
        self.mint_with_ttl(label, ports, exec, TOKEN_TTL)
    }

    fn mint_with_ttl(
        &self,
        label: String,
        ports: Vec<u16>,
        exec: Option<Vec<String>>,
        ttl: Duration,
    ) -> String {
        let bytes: [u8; 32] = rand::rng().random();
        let token: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
        let now = Instant::now();
        let mut pending = self.pending.lock().unwrap();
        // Pruned on the way in as well as on the way out. A token that is minted
        // and then never presented is the ordinary case -- an enrollment that
        // was set up and did not happen -- and pruning only in `claim` left
        // every one of those in memory for the life of the daemon.
        pending.retain(|_, t| t.expires > now);
        pending.insert(
            token.clone(),
            PendingToken {
                label,
                ports,
                exec,
                expires: now + ttl,
            },
        );
        token
    }

    /// Claim a token. Single use: a valid claim consumes it and returns what
    /// it was minted with; reused, expired, or unknown tokens return None.
    pub fn claim(&self, token: &str) -> Option<Claim> {
        let mut pending = self.pending.lock().unwrap();
        let now = Instant::now();
        pending.retain(|_, t| t.expires > now);
        pending.remove(token).map(|t| Claim {
            label: t.label,
            ports: t.ports,
            exec: t.exec,
        })
    }
}

/// A peer key pinned at enrollment
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pin {
    pub key: String,
    pub label: String,
}

/// Pinned peers, persisted as JSON next to the daemon key
pub struct Pins {
    path: PathBuf,
    /// Held across each read-modify-write below. The file is the only copy, and
    /// enrollments are handled one task per incoming connection, so without
    /// this two peers arriving together each write back what they read and one
    /// of the two pins is lost -- that workload is then unauthorized at the next
    /// restart, having been told it was enrolled.
    writing: Mutex<()>,
}

impl Pins {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            writing: Mutex::new(()),
        }
    }

    pub fn load(&self) -> Result<Vec<Pin>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let data = std::fs::read(&self.path)
            .with_context(|| format!("failed to read {}", self.path.display()))?;
        serde_json::from_slice(&data)
            .with_context(|| format!("failed to parse {}", self.path.display()))
    }

    pub fn add(&self, key: &str, label: &str) -> Result<()> {
        let _writing = self.writing.lock().unwrap();
        let mut pins = self.load()?;
        pins.retain(|p| p.key != key);
        pins.push(Pin {
            key: key.to_string(),
            label: label.to_string(),
        });
        self.save(&pins)
    }

    pub fn remove(&self, key: &str) -> Result<()> {
        let _writing = self.writing.lock().unwrap();
        let mut pins = self.load()?;
        pins.retain(|p| p.key != key);
        self.save(&pins)
    }

    /// Atomic and 0600, via the shared writer: a pin is an authorization, and a
    /// half-written pin file is a daemon that no longer trusts anyone.
    fn save(&self, pins: &[Pin]) -> Result<()> {
        crate::state::write_json(&self.path, &pins)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_single_use() {
        let tokens = Tokens::default();
        let token = tokens.mint("rustdev".to_string(), vec![5432], None);
        assert_eq!(
            tokens.claim(&token),
            Some(Claim {
                label: "rustdev".to_string(),
                ports: vec![5432],
                exec: None,
            })
        );
        assert_eq!(tokens.claim(&token), None);
    }

    #[test]
    fn unknown_token_fails() {
        let tokens = Tokens::default();
        assert_eq!(tokens.claim("nope"), None);
    }

    #[test]
    fn expired_token_fails() {
        let tokens = Tokens::default();
        let token = tokens.mint_with_ttl("rustdev".to_string(), vec![], None, Duration::ZERO);
        assert_eq!(tokens.claim(&token), None);
    }

    /// A token that is minted and never presented is the ordinary case -- an
    /// enrollment that was set up and did not happen. Pruning only in `claim`
    /// meant nobody ever collected those, and they sat there for the life of
    /// the daemon.
    #[test]
    fn minting_clears_out_what_has_expired() {
        let tokens = Tokens::default();
        for _ in 0..4 {
            tokens.mint_with_ttl("nobody-came".to_string(), vec![], None, Duration::ZERO);
        }
        let live = tokens.mint("rustdev".to_string(), vec![], None);

        let pending = tokens.pending.lock().unwrap();
        assert_eq!(pending.len(), 1, "expired tokens were kept");
        assert!(pending.contains_key(&live), "the live token was pruned");
    }

    #[test]
    fn pins_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ig-pins-test-{}", std::process::id()));
        let pins = Pins::new(dir.join("peers.json"));

        assert!(pins.load().unwrap().is_empty());
        pins.add("k1", "rustdev").unwrap();
        pins.add("k2", "webdev").unwrap();
        pins.add("k1", "rustdev2").unwrap(); // re-pin replaces

        let loaded = pins.load().unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(
            loaded.iter().find(|p| p.key == "k1").unwrap().label,
            "rustdev2"
        );

        pins.remove("k2").unwrap();
        assert_eq!(pins.load().unwrap().len(), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Enrollments arrive one task per connection, so two can land together.
    /// Every one of them has to be in the file afterwards: a peer told it was
    /// enrolled and then missing from the pins is a peer that cannot come back.
    #[test]
    fn pins_added_at_the_same_time_all_survive() {
        let dir = std::env::temp_dir().join(format!("ig-pins-race-{}", std::process::id()));
        let pins = std::sync::Arc::new(Pins::new(dir.join("peers.json")));

        let writers: Vec<_> = (0..8)
            .map(|n| {
                let pins = pins.clone();
                std::thread::spawn(move || pins.add(&format!("k{n}"), "label").unwrap())
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }

        assert_eq!(pins.load().unwrap().len(), 8, "a concurrent pin was lost");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
