//! What a running daemon was told, kept across restarts.
//!
//! Dialed peers, grants, the backend behind a port, and where a peer's port
//! lands here were all memory only. A restart dropped every one of them without
//! saying so, which is the worst shape a bug can take: `ig status` showed the
//! peer or port a moment earlier, and nothing reports that it is gone until
//! something fails to connect. The workaround was to re-declare everything from
//! the unit file, which quietly demotes a live control plane back into a config
//! file.
//!
//! So the control socket writes what it is told. Only the control socket does:
//! declarations passed to `ig daemon` are an overlay for that run, applied on
//! top after this file is restored. Otherwise removing `-e 22` from a unit
//! would leave the port exposed forever, because an earlier boot had recorded
//! it -- a config file you cannot edit your way out of.
//!
//! That distinction is kept by making `State` the record itself rather than a
//! summary of live state. The daemon holds one, the control socket is the only
//! thing that edits it, and saving writes it out verbatim. Reading the answer
//! back off the running daemon instead -- which is what a `snapshot()` over the
//! live grant and service tables amounts to -- cannot tell an overlay from a
//! declaration, so the first `expose` after boot would quietly adopt every
//! `-e`, `--service` and `--bind` the unit file happened to pass.

use crate::service::BackendSpec;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Bumped when a field changes meaning. A daemon that meets a newer file stops
/// rather than guessing at it and writing the guess back. v2 added
/// `exec_grants`: an older build silently drops fields it does not know and
/// writes the loss back, so it must refuse a v2 file rather than eat the exec
/// grants on the next save.
const VERSION: u32 = 3;

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct State {
    #[serde(default)]
    pub version: u32,
    /// Peers this daemon should actively dial and keep reconnected. Pinned
    /// peers live in `<key>.peers.json`: a pin is authorization, while this is
    /// intent to phone home to that peer.
    #[serde(default)]
    pub dial_peers: BTreeSet<String>,
    /// `(port, grantee)`, flat rather than keyed by port: one port can be
    /// granted to several peers, and a map would bury that. A set, so granting
    /// twice records once and the file has a stable order.
    #[serde(default)]
    pub grants: BTreeSet<(u16, String)>,
    /// What each exposed port is backed by, when something was declared.
    #[serde(default)]
    pub services: BTreeMap<u16, BackendSpec>,
    /// Announced port -> the local port it is remapped onto.
    #[serde(default)]
    pub binds: BTreeMap<u16, u16>,
    /// Grantee key -> the command that peer may run over `ig exec`. Keyed by
    /// the peer, not a port: exec is a capability granted to a peer, and unlike
    /// a forward it never becomes a local listener. Default deny -- a peer not
    /// named here cannot exec.
    #[serde(default)]
    pub exec_grants: BTreeMap<String, Vec<String>>,
    /// Peer key -> the addresses an invite said it could be reached at. A
    /// head start for the dial, kept because without it a restart on a
    /// network with no way to the public lookup -- a LAN, an air gap -- has
    /// no way back to a peer it was talking to a moment ago.
    #[serde(default)]
    pub known_addrs: BTreeMap<String, iroh::EndpointAddr>,
}

impl State {
    pub fn is_empty(&self) -> bool {
        self.dial_peers.is_empty()
            && self.grants.is_empty()
            && self.services.is_empty()
            && self.binds.is_empty()
            && self.exec_grants.is_empty()
            && self.known_addrs.is_empty()
    }

    /// Record that this daemon should actively dial `peer`.
    pub fn dial_peer(&mut self, peer: &str) {
        self.dial_peers.insert(peer.to_string());
    }

    /// Record where an invite said `addr.id` can be reached.
    pub fn know_addr(&mut self, addr: iroh::EndpointAddr) {
        self.known_addrs.insert(addr.id.to_string(), addr);
    }

    /// Record a grant, and the backend it was declared with if any.
    pub fn grant(&mut self, port: u16, grantees: &[String], backend: Option<&BackendSpec>) {
        for grantee in grantees {
            self.grants.insert((port, grantee.clone()));
        }
        if let Some(spec) = backend {
            self.services.insert(port, spec.clone());
        }
    }

    /// Forget a grant. Losing the last grantee retires the port's backend with
    /// it, the same rule the live registry follows: a port nobody can reach has
    /// no backend to describe.
    pub fn revoke(&mut self, port: u16, grantee: Option<&str>) {
        match grantee {
            Some(grantee) => {
                self.grants.remove(&(port, grantee.to_string()));
            }
            None => self.grants.retain(|(p, _)| *p != port),
        }
        if !self.grants.iter().any(|(p, _)| *p == port) {
            self.services.remove(&port);
        }
    }

    /// Forget every grant naming `grantee`, for `peer rm`.
    pub fn revoke_grantee(&mut self, grantee: &str) {
        let ports: Vec<u16> = self
            .grants
            .iter()
            .filter(|(_, g)| g == grantee)
            .map(|(p, _)| *p)
            .collect();
        self.grants.retain(|(_, g)| g != grantee);
        for port in ports {
            if !self.grants.iter().any(|(p, _)| *p == port) {
                self.services.remove(&port);
            }
        }
    }

    /// Record that `grantee` may run `command` over `ig exec`, replacing any
    /// command it had.
    pub fn exec_grant(&mut self, grantee: &str, command: Vec<String>) {
        self.exec_grants.insert(grantee.to_string(), command);
    }

    /// Withdraw a peer's permission to exec.
    pub fn exec_revoke(&mut self, grantee: &str) {
        self.exec_grants.remove(grantee);
    }

    /// Forget every persistent declaration attached to `peer`, for `peer rm`.
    pub fn forget_peer(&mut self, peer: &str) {
        self.dial_peers.remove(peer);
        self.revoke_grantee(peer);
        self.exec_grants.remove(peer);
        self.known_addrs.remove(peer);
    }

    /// Record where an announced port should land, or forget the remap.
    pub fn remap(&mut self, port: u16, local: Option<u16>) {
        match local {
            Some(local) => {
                self.binds.insert(port, local);
            }
            None => {
                self.binds.remove(&port);
            }
        }
    }
}

/// Cheap to clone so a save can be handed to a blocking thread without the
/// caller giving up its handle: the write ends in fsync, which has no business
/// running on a runtime thread that is also carrying tunnels.
#[derive(Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    /// Beside the key, like the pin file. Everything one identity owns sits in
    /// one directory, so pointing `--key` elsewhere carries its state along
    /// rather than silently sharing the last daemon's.
    pub fn new(key_path: &Path) -> Self {
        Self {
            path: PathBuf::from(format!("{}.state.json", key_path.display())),
        }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<State> {
        if !self.path.exists() {
            return Ok(State::default());
        }
        let data = std::fs::read(&self.path)
            .with_context(|| format!("failed to read {}", self.path.display()))?;
        let state: State = serde_json::from_slice(&data)
            .with_context(|| format!("{} is not readable state", self.path.display()))?;
        if state.version > VERSION {
            anyhow::bail!(
                "{} was written by a newer ig (state version {}, this build understands {VERSION})",
                self.path.display(),
                state.version
            );
        }
        Ok(state)
    }

    /// The version is stamped here rather than by every caller, so a record
    /// built elsewhere cannot forget it and write a file that reads as v0.
    pub fn save(&self, state: &State) -> Result<()> {
        let mut out = state.clone();
        out.version = VERSION;
        write_json(&self.path, &out)
    }
}

/// Write JSON where an interrupted write cannot destroy what was there: a full
/// write to a sibling, then a rename, which is atomic within a filesystem.
///
/// 0600 throughout. A grant is an access decision and a pin is an
/// authorization; neither belongs to whatever the umask happens to be.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let data = serde_json::to_vec_pretty(value)?;
    let tmp = PathBuf::from(format!("{}.{}.tmp", path.display(), std::process::id()));

    write_private(&tmp, &data).with_context(|| format!("failed to write {}", tmp.display()))?;

    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("failed to replace {}", path.display()));
    }
    Ok(())
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempdir::Dir, Store) {
        let dir = tempdir::Dir::new();
        let store = Store::new(&dir.path().join("key"));
        (dir, store)
    }

    #[test]
    fn a_missing_file_is_empty_state_not_an_error() {
        let (_dir, store) = store();
        assert!(store.load().unwrap().is_empty());
    }

    fn tcp(upstream: &str) -> BackendSpec {
        BackendSpec::Tcp {
            upstream: upstream.to_string(),
        }
    }

    #[test]
    fn granting_twice_records_once() {
        let mut state = State::default();
        state.grant(22, &["abc".into()], Some(&tcp("a:1")));
        state.grant(22, &["abc".into()], Some(&tcp("a:1")));
        assert_eq!(state.grants.len(), 1);
    }

    #[test]
    fn the_last_grantee_takes_the_backend_with_it() {
        let mut state = State::default();
        state.grant(22, &["abc".into(), "def".into()], Some(&tcp("a:1")));

        state.revoke(22, Some("abc"));
        assert!(state.services.contains_key(&22), "still granted to def");

        state.revoke(22, Some("def"));
        assert!(
            !state.services.contains_key(&22),
            "a port nobody can reach kept its backend"
        );
    }

    #[test]
    fn removing_a_peer_takes_the_ports_only_it_could_reach() {
        let mut state = State::default();
        state.grant(22, &["abc".into()], Some(&tcp("a:1")));
        state.grant(80, &["abc".into(), "def".into()], Some(&tcp("b:1")));

        state.revoke_grantee("abc");
        assert!(!state.services.contains_key(&22), "22 was abc's alone");
        assert!(state.services.contains_key(&80), "80 is still def's");
        assert_eq!(state.grants, [(80, "def".to_string())].into());
    }

    #[test]
    fn what_was_saved_comes_back() {
        let (_dir, store) = store();
        let mut state = State {
            dial_peers: ["peer-a".into()].into(),
            grants: [(22, "abc".into()), (22, "def".into())].into(),
            ..State::default()
        };
        state.binds.insert(22, 2222);
        state.services.insert(5432, tcp("db:5432"));

        store.save(&state).unwrap();
        let back = store.load().unwrap();

        assert_eq!(back.grants, state.grants);
        assert_eq!(back.dial_peers, state.dial_peers);
        assert_eq!(back.binds, state.binds);
        assert_eq!(back.services.len(), 1);
        // Stamped on save, so an older build meeting this file can tell.
        assert_eq!(back.version, VERSION);
    }

    #[test]
    fn forgetting_a_peer_drops_its_dial_intent_and_its_grants() {
        let mut state = State::default();
        state.dial_peer("abc");
        state.dial_peer("def");
        state.grant(22, &["abc".into()], Some(&tcp("a:1")));
        state.grant(80, &["abc".into(), "def".into()], Some(&tcp("b:1")));
        state.exec_grant("abc", vec!["bash".into(), "-c".into()]);

        state.forget_peer("abc");

        assert_eq!(state.dial_peers, ["def".to_string()].into());
        assert!(!state.services.contains_key(&22), "22 was abc's alone");
        assert!(state.services.contains_key(&80), "80 is still def's");
        assert_eq!(state.grants, [(80, "def".to_string())].into());
        assert!(
            !state.exec_grants.contains_key("abc"),
            "exec grant outlived the peer"
        );
    }

    #[test]
    fn exec_grants_round_trip_and_revoke() {
        let (_dir, store) = store();
        let mut state = State::default();
        state.exec_grant("abc", vec!["bash".into(), "-c".into()]);
        store.save(&state).unwrap();
        assert_eq!(
            store.load().unwrap().exec_grants.get("abc"),
            Some(&vec!["bash".to_string(), "-c".to_string()])
        );

        state.exec_revoke("abc");
        assert!(state.exec_grants.is_empty());
        assert!(state.is_empty());
    }

    #[test]
    fn the_file_is_not_readable_by_anyone_else() {
        let (_dir, store) = store();
        store.save(&State::default()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "grants decide access; 0600 or nothing");
        }
    }

    #[test]
    fn a_newer_file_stops_the_daemon_rather_than_being_guessed_at() {
        let (_dir, store) = store();
        std::fs::write(store.path(), br#"{"version": 999}"#).unwrap();
        let err = store.load().unwrap_err().to_string();
        assert!(err.contains("newer ig"), "unhelpful: {err}");
    }

    #[test]
    fn a_save_that_lands_leaves_no_temporary_behind() {
        let (dir, store) = store();
        store.save(&State::default()).unwrap();
        let strays: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(strays.is_empty(), "left {} temp file(s)", strays.len());
    }

    /// A directory that removes itself, so these tests do not depend on a crate
    /// the binary would otherwise never need.
    mod tempdir {
        use std::path::{Path, PathBuf};
        pub struct Dir(PathBuf);
        impl Dir {
            pub fn new() -> Self {
                use std::sync::atomic::{AtomicU32, Ordering};
                static NEXT: AtomicU32 = AtomicU32::new(0);
                let path = std::env::temp_dir().join(format!(
                    "ig-state-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                std::fs::create_dir_all(&path).unwrap();
                Dir(path)
            }
            #[cfg(test)]
            pub fn path(&self) -> &Path {
                &self.0
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
}
