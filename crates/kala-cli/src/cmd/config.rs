use crate::{cli::ConfigAction, error::CliError};
use kala_system::system::settings;

pub fn run(args: &ConfigAction) -> Result<String, CliError> {
    let (dir, key) = match args {
        ConfigAction::List { dir } => (dir, None),
        ConfigAction::Set { dir, key, value } => {
            settings::change(dir, key, Some(value)).map_err(|e| CliError::User(e.to_string()))?;
            (dir, Some(key))
        }
        ConfigAction::Reset { dir, key } => {
            settings::change(dir, key, None).map_err(|e| CliError::User(e.to_string()))?;
            (dir, Some(key))
        }
    };
    let effective = settings::load(dir).map_err(|e| CliError::Store(e.to_string()))?;
    let mut out = String::new();
    for name in settings::KEYS {
        if key.is_none_or(|k| k == name) {
            let value = effective
                .value(name)
                .map_err(|e| CliError::Store(e.to_string()))?;
            out.push_str(&format!("{name}={value}\n"));
        }
    }
    Ok(out)
}
