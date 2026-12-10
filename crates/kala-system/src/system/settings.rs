//! Operator settings recorded as temporal facts on the system marker.
use super::*;
use std::time::Duration;

/// Effective settings for a server process. Changes take effect on restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub checkpoint_log_size: u64,
    pub checkpoint_delta_percent: u8,
    pub checkpoint_interval: Duration,
    pub checkpoint_on_shutdown: bool,
    pub replication_mode: String,
    pub max_write_rows: usize,
    pub max_write_primitives: usize,
    pub max_transaction_forms: usize,
    pub max_transaction_bytes: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            checkpoint_log_size: 64 << 20,
            checkpoint_delta_percent: 25,
            checkpoint_interval: Duration::from_secs(15 * 60),
            checkpoint_on_shutdown: true,
            replication_mode: "none".into(),
            max_write_rows: 10000,
            max_write_primitives: 10000,
            max_transaction_forms: 256,
            max_transaction_bytes: 16 << 20,
        }
    }
}

pub const KEYS: [&str; 9] = [
    "checkpoint-log-size",
    "checkpoint-delta-percent",
    "checkpoint-interval",
    "checkpoint-on-shutdown",
    "replication",
    "max-write-rows",
    "max-write-primitives",
    "max-transaction-forms",
    "max-transaction-bytes",
];

impl Settings {
    pub fn value(&self, key: &str) -> Result<String, SystemError> {
        Ok(match key {
            "checkpoint-log-size" => self.checkpoint_log_size.to_string(),
            "checkpoint-delta-percent" => self.checkpoint_delta_percent.to_string(),
            "checkpoint-interval" => self.checkpoint_interval.as_secs().to_string(),
            "checkpoint-on-shutdown" => self.checkpoint_on_shutdown.to_string(),
            "replication" => self.replication_mode.clone(),
            "max-write-rows" => self.max_write_rows.to_string(),
            "max-write-primitives" => self.max_write_primitives.to_string(),
            "max-transaction-forms" => self.max_transaction_forms.to_string(),
            "max-transaction-bytes" => self.max_transaction_bytes.to_string(),
            _ => return Err(SystemError::InvalidSetting),
        })
    }

    fn apply(&mut self, key: &str, v: &str) -> Result<(), SystemError> {
        let positive = || {
            v.parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or(SystemError::InvalidSetting)
        };
        let bounded = |max| {
            positive().and_then(|n| (n <= max).then_some(n).ok_or(SystemError::InvalidSetting))
        };
        match key {
            "checkpoint-delta-percent" => self.checkpoint_delta_percent = bounded(100)? as u8,
            "checkpoint-log-size" => self.checkpoint_log_size = positive()? as u64,
            "checkpoint-interval" => {
                self.checkpoint_interval = Duration::from_secs(positive()? as u64)
            }
            "checkpoint-on-shutdown" => {
                self.checkpoint_on_shutdown = v.parse().map_err(|_| SystemError::InvalidSetting)?
            }
            "replication" if matches!(v, "none" | "async-standby") => {
                self.replication_mode = v.into()
            }
            "max-write-rows" => self.max_write_rows = bounded(10000)?,
            "max-write-primitives" => self.max_write_primitives = bounded(10000)?,
            "max-transaction-forms" => self.max_transaction_forms = bounded(256)?,
            "max-transaction-bytes" => self.max_transaction_bytes = bounded(16 << 20)?,
            _ => return Err(SystemError::InvalidSetting),
        }
        Ok(())
    }
}

fn current(world: &World, marker: EntityId, key: &str) -> Result<Option<String>, SystemError> {
    if world.attribute(key).is_none() {
        return Ok(None);
    }
    match &world
        .as_of(marker, key, world.latest_tick())
        .map_err(store)?[..]
    {
        [] => Ok(None),
        [Value::Str(s)] => Ok(Some(s.clone())),
        _ => Err(SystemError::InvalidSystem),
    }
}

pub(super) fn from_world(world: &World) -> Result<Settings, SystemError> {
    validate(world)?;
    let marker = world
        .entity_by_handle(VERSION_HANDLE)
        .ok_or(SystemError::InvalidSystem)?;
    let mut settings = Settings::default();
    for key in KEYS {
        if let Some(value) = current(world, marker, key)? {
            settings.apply(key, &value)?;
        }
    }
    Ok(settings)
}

/// Read effective values. An existing empty directory uses the built-in defaults.
pub fn load(dir: &Path) -> Result<Settings, SystemError> {
    require_directory(dir)?;
    let path = dir.join("system.kala");
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Settings::default()),
        Ok(m) if m.is_file() => {}
        _ => return Err(SystemError::InvalidSystem),
    }
    from_world(&World::open_snapshot(&path, kala_core::log::DEFAULT_BUSY_TIMEOUT).map_err(store)?)
}

/// Set or reset one setting. The native writer lock covers the read-modify-write.
pub fn change(dir: &Path, key: &str, value: Option<&str>) -> Result<(), SystemError> {
    if !KEYS.contains(&key) {
        return Err(SystemError::InvalidSetting);
    }
    let mut checked = Settings::default();
    let value = value
        .map(|s| {
            checked.apply(key, s)?;
            checked.value(key)
        })
        .transpose()?;
    let mut open = Open {
        recovery: Recovery::Refuse,
        busy_timeout: kala_core::log::DEFAULT_BUSY_TIMEOUT,
        recovered: None,
        conflicted: false,
    };
    let mut owned = writer(dir, &mut open)?
        .into_locked_transaction()
        .map_err(store)?;
    let world = owned.world();
    let marker = world
        .entity_by_handle(VERSION_HANDLE)
        .ok_or(SystemError::InvalidSystem)?;
    let before = current(world, marker, key)?;
    if value == before {
        return Ok(());
    }
    let declare = world.attribute(key).is_none();
    let tick = next_tick(world)?;
    owned
        .with(|txn| {
            if declare {
                txn.declare_attribute(AttrDef::new(
                    key,
                    ValueType::Str,
                    Kind::State,
                    Cardinality::One,
                ))?;
            }
            if let Some(old) = before {
                txn.retract(marker, key, Value::Str(old), Some(tick))?;
            }
            if let Some(new) = value {
                txn.assert(marker, key, Value::Str(new), Some(tick))?;
            }
            Ok(())
        })
        .map_err(store)?;
    owned.commit().1.map_err(store)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_are_audited_and_reset_restores_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let default = Settings::default();
        assert_eq!(load(dir).unwrap(), default);
        assert!(!dir.join("system.kala").exists());
        for (key, value) in [
            ("replication", "sync"),
            ("max-write-rows", "10001"),
            ("checkpoint-log-size", "0"),
            ("checkpoint-delta-percent", "0"),
            ("checkpoint-delta-percent", "101"),
        ] {
            assert_eq!(
                change(dir, key, Some(value)),
                Err(SystemError::InvalidSetting)
            );
        }
        assert!(!dir.join("system.kala").exists());
        change(dir, "checkpoint-delta-percent", Some("10")).unwrap();
        assert_eq!(load(dir).unwrap().checkpoint_delta_percent, 10);
        change(dir, "checkpoint-delta-percent", None).unwrap();
        change(dir, "checkpoint-log-size", Some("4096")).unwrap();
        assert_eq!(load(dir).unwrap().checkpoint_log_size, 4096);
        change(dir, "checkpoint-log-size", None).unwrap();
        assert_eq!(load(dir).unwrap(), default);
        let world = World::open_read_only(&dir.join("system.kala")).unwrap();
        let marker = world.entity_by_handle(VERSION_HANDLE).unwrap();
        assert_eq!(
            world.history(marker, "checkpoint-log-size").unwrap().len(),
            2
        );
        validate_restore(&world).unwrap();
    }
}
