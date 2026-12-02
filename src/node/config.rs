//! `VITRAL_NODE`, `VITRAL_NODE_WORKERS` and `VITRAL_NODE_EGRESS`.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// No Node. The engine never starts it.
    Off,
    /// A separate runner connects to the engine. The production form; not implemented yet.
    Sidecar,
    /// The engine starts Node itself, under its own OS user. Local development only.
    SpawnUnsafe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Egress {
    /// Outbound requests go through the engine's guard.
    Guarded,
    /// Outbound requests go straight out, unguarded.
    Direct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeConfig {
    pub mode: Mode,
    pub workers: usize,
    pub egress: Egress,
}

pub const DEFAULT_WORKERS: usize = 4;
pub const MAX_WORKERS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

impl NodeConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Pure over a lookup so tests need no process environment. An unset or empty variable takes
    /// its default; a value that is set and wrong is an error, never silently replaced.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let get = |name: &str| {
            lookup(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let mode = match get("VITRAL_NODE").as_deref() {
            None => Mode::Off,
            Some("sidecar") => Mode::Sidecar,
            Some("spawn-unsafe") => Mode::SpawnUnsafe,
            Some(other) => {
                return Err(ConfigError(format!(
                    "VITRAL_NODE={other:?} is not valid: use \"sidecar\" or \"spawn-unsafe\", or leave it unset \
                     (there is no plain \"spawn\": starting Node from the engine is unsafe, and the name says so)"
                )));
            }
        };
        let workers = match get("VITRAL_NODE_WORKERS") {
            None => DEFAULT_WORKERS,
            Some(v) => match v.parse::<usize>() {
                Ok(n) if (1..=MAX_WORKERS).contains(&n) => n,
                _ => {
                    return Err(ConfigError(format!(
                        "VITRAL_NODE_WORKERS={v:?} is not valid: use a whole number from 1 to {MAX_WORKERS}"
                    )));
                }
            },
        };
        let egress = match get("VITRAL_NODE_EGRESS").as_deref() {
            None | Some("guarded") => Egress::Guarded,
            Some("direct") => Egress::Direct,
            Some(other) => {
                return Err(ConfigError(format!(
                    "VITRAL_NODE_EGRESS={other:?} is not valid: use \"guarded\" (default) or \"direct\""
                )));
            }
        };
        Ok(NodeConfig {
            mode,
            workers,
            egress,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(pairs: &[(&str, &str)]) -> Result<NodeConfig, ConfigError> {
        NodeConfig::from_lookup(|name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn defaults_are_off() {
        let c = parse(&[]).unwrap();
        assert_eq!(
            c,
            NodeConfig {
                mode: Mode::Off,
                workers: 4,
                egress: Egress::Guarded
            }
        );
        assert_eq!(parse(&[("VITRAL_NODE", "")]).unwrap().mode, Mode::Off);
        assert_eq!(parse(&[("VITRAL_NODE", "  ")]).unwrap().mode, Mode::Off);
    }

    #[test]
    fn modes() {
        assert_eq!(
            parse(&[("VITRAL_NODE", "sidecar")]).unwrap().mode,
            Mode::Sidecar
        );
        assert_eq!(
            parse(&[("VITRAL_NODE", "spawn-unsafe")]).unwrap().mode,
            Mode::SpawnUnsafe
        );
    }

    #[test]
    fn plain_spawn_and_other_values_are_errors() {
        for bad in ["spawn", "on", "true", "1", "Sidecar", "spawn_unsafe"] {
            let err = parse(&[("VITRAL_NODE", bad)]).unwrap_err();
            assert!(err.0.contains("VITRAL_NODE"), "{err}");
        }
        assert!(
            parse(&[("VITRAL_NODE", "spawn")])
                .unwrap_err()
                .0
                .contains("no plain")
        );
    }

    #[test]
    fn workers_range() {
        assert_eq!(parse(&[("VITRAL_NODE_WORKERS", "1")]).unwrap().workers, 1);
        assert_eq!(parse(&[("VITRAL_NODE_WORKERS", "64")]).unwrap().workers, 64);
        assert_eq!(parse(&[("VITRAL_NODE_WORKERS", "")]).unwrap().workers, 4);
        for bad in ["0", "65", "-1", "four", "2.5"] {
            assert!(parse(&[("VITRAL_NODE_WORKERS", bad)]).is_err(), "{bad}");
        }
    }

    #[test]
    fn egress() {
        assert_eq!(
            parse(&[("VITRAL_NODE_EGRESS", "guarded")]).unwrap().egress,
            Egress::Guarded
        );
        assert_eq!(
            parse(&[("VITRAL_NODE_EGRESS", "direct")]).unwrap().egress,
            Egress::Direct
        );
        assert!(parse(&[("VITRAL_NODE_EGRESS", "open")]).is_err());
    }
}
