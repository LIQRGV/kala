//! Single publisher, private temporary world. Each timing is a fresh process.
use super::*;
use std::path::PathBuf;

fn cache(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn child(path: &Path, mode: &str, tail: usize, trial: usize, replay: u64) -> Result<()> {
    let output = Command::new(std::env::current_exe()?)
        .args(["--checkpoint-sample", mode])
        .arg(path)
        .arg(tail.to_string())
        .output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    let row = String::from_utf8(output.stdout)?;
    let actual = row
        .split(',')
        .next()
        .ok_or("missing replay count")?
        .parse::<u64>()?;
    if actual != replay {
        return Err(format!("{mode} replayed {actual} transactions, expected {replay}").into());
    }
    print!("{tail},{trial},{mode},{row}");
    Ok(())
}

fn name_at_tip(tail: usize) -> Result<&'static str> {
    match tail {
        0 => Ok("Captain"),
        20 => Ok("Admiral"),
        2000 | 2001 => Ok("Navigator"),
        _ => Err("unknown fixture stage".into()),
    }
}

pub(super) fn sample(mode: &str, path: &Path, tail: usize) -> Result<()> {
    let start = Instant::now();
    let world = World::open_read_only(path)?;
    let open = start.elapsed().as_micros();
    let start = Instant::now();
    let saving = matches!(mode, "save-base" | "save-full");
    if mode == "save-delta" {
        world.checkpoint_incremental(25)?;
    }
    if saving {
        world.checkpoint()?;
    }
    let save = if saving || mode == "save-delta" {
        start.elapsed().as_micros()
    } else {
        0
    };
    let bytes = match mode {
        "save-base" => fs::metadata(cache(path, ".checkpoint.0"))?.len(),
        "save-full" | "save-delta" => fs::metadata(cache(path, ".checkpoint.1"))?.len(),
        _ => 0,
    };
    if mode == "save-delta" {
        use std::io::Read;
        let mut magic = [0; 8];
        fs::File::open(cache(path, ".checkpoint.1"))?.read_exact(&mut magic)?;
        assert_eq!(
            &magic,
            if tail == 2001 {
                b"KALACK04"
            } else {
                b"KALADL01"
            }
        );
    }
    let guide = world.entity_by_handle("guide").ok_or("missing guide")?;
    let start = Instant::now();
    assert_eq!(
        world.at_canon(TxId(2)).as_of(guide, "name", Tick(-5))?,
        [Value::Str("Scout".into())]
    );
    let query = start.elapsed().as_micros();
    assert_eq!(
        world.as_of(guide, "name", Tick(-5))?,
        [Value::Str(name_at_tip(tail)?.into())]
    );
    println!(
        "{},{open},{save},{bytes},{query},{}",
        world.replayed_commits(),
        rss_kib("VmHWM:").map_or_else(|| "NA".into(), |k| k.to_string())
    );
    Ok(())
}

fn advance(path: &Path, from: usize, to: usize) -> Result<()> {
    let mut world = World::open(path)?;
    let guide = world.entity_by_handle("guide").ok_or("missing guide")?;
    let original = world
        .entries()
        .find(|e| e.tx == TxId(2) && matches!(e.body, kala_core::log::EntryBody::Fact { .. }))
        .ok_or("missing original")?
        .id;
    world.correct(
        original,
        Correction::Replace {
            value: Some(Value::Str(name_at_tip(to)?.into())),
            tick: None,
            op: None,
            precision: None,
        },
    )?;
    for i in from + 1..to {
        world.assert(
            guide,
            "score",
            Value::I64(i as i64),
            Some(Tick((LARGE.2 + i) as i64)),
        )?;
    }
    Ok(())
}

pub(super) fn run(compare: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("large.kala");
    let base = generate(&path, LARGE.1, LARGE.2)?;
    println!(
        "tail_commits,trial,mode,replayed_commits,open_us,save_us,new_bytes,query_us,peak_kib"
    );
    for trial in 1..=5 {
        child(&path, "save-base", 0, trial, base.0)?;
        child(&path, "open-base", 0, trial, 0)?;
        if trial != 5 {
            fs::remove_file(cache(&path, ".checkpoint.0"))?;
        }
    }
    let full = cache(&path, ".checkpoint.1");
    for (from, to) in [(0, 20), (20, 2000), (2000, 2001)] {
        if to == 2001 {
            if !compare {
                break;
            }
            let mut writer = World::open(&path)?;
            let guide = writer.entity_by_handle("guide").ok_or("missing guide")?;
            writer.assert(
                guide,
                "note",
                Value::Str("x".repeat(8 << 20)),
                Some(Tick(150_000)),
            )?;
        } else {
            advance(&path, from, to)?;
        }
        for trial in 1..=5 {
            child(&path, "base-replay", to, trial, to as u64)?;
            let order = if trial % 2 == 1 {
                ["full", "delta"]
            } else {
                ["delta", "full"]
            };
            for kind in order {
                if kind == "delta" && !compare {
                    continue;
                }
                child(&path, &format!("save-{kind}"), to, trial, to as u64)?;
                child(&path, &format!("open-{kind}"), to, trial, 0)?;
                fs::remove_file(&full)?;
            }
        }
    }
    Ok(())
}
