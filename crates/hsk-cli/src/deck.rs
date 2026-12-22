use std::{
    fs, io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use hsk_sources::{Environment, Visibility};

#[derive(Args)]
pub(crate) struct Deck {
    /// Select this run directory. Defaults to the most recently updated ledger.
    #[arg(long)]
    run: Option<PathBuf>,
    /// Load the runs root from this HSK config when choosing the latest run.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Print one terminal frame and exit.
    #[arg(long)]
    snapshot: bool,
    /// Snapshot width in columns.
    #[arg(long, requires = "snapshot", value_parser = clap::value_parser!(u16).range(1..=500))]
    width: Option<u16>,
    /// Snapshot height in rows.
    #[arg(long, requires = "snapshot", value_parser = clap::value_parser!(u16).range(1..=200))]
    height: Option<u16>,
    /// J-Deck executable to launch.
    #[arg(long, default_value = "hk-deck-charm")]
    deck_bin: PathBuf,
}

fn directory(path: &Path) -> Result<()> {
    // A trailing slash otherwise makes lstat follow a directory symlink.
    let normalized: PathBuf = path.components().collect();
    let metadata = fs::symlink_metadata(normalized)
        .with_context(|| format!("cannot read directory {}", path.display()))?;
    ensure!(
        metadata.is_dir(),
        "expected a directory at {}",
        path.display()
    );
    Ok(())
}

// Directory entries may disappear while another supervisor is cleaning up runs.
fn ledger_mtime(dir: &Path) -> io::Result<Option<SystemTime>> {
    match fs::symlink_metadata(dir.join("run.jsonl")) {
        Ok(meta) if meta.is_file() => meta.modified().map(Some),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn latest(root: &Path, visibility: &Visibility) -> Result<PathBuf> {
    directory(root)?;
    let mut best = None;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if !visibility.is_private_path(&path)
            && entry.file_type()?.is_dir()
            && let Some(time) = ledger_mtime(&path)?
        {
            let candidate = (time, path);
            if best.as_ref().is_none_or(|previous| &candidate > previous) {
                best = Some(candidate);
            }
        }
    }
    best.map(|(_, path)| path).with_context(|| {
        format!(
            "no run containing a regular run.jsonl under {}",
            root.display()
        )
    })
}

impl Deck {
    pub(crate) fn open(self) -> Result<u8> {
        let run = match self.run {
            Some(path) => path,
            None => {
                let config =
                    crate::public_sources::load(&Environment::capture(), self.config.as_deref())?;
                latest(&config.runs_root, &Visibility::new(&config))?
            }
        };
        directory(&run)?;
        ensure!(
            ledger_mtime(&run)?.is_some(),
            "expected a regular run.jsonl in {}",
            run.display()
        );
        let mut command = Command::new(&self.deck_bin);
        command
            .args(["--view", "agent"])
            .env("JDECK_HSK_RUN_DIR", run.canonicalize()?);
        if self.snapshot {
            command.arg("--snapshot").stdin(Stdio::null());
        }
        for (flag, value) in [("--width", self.width), ("--height", self.height)] {
            if let Some(value) = value {
                command.arg(flag).arg(value.to_string());
            }
        }
        Err(command.exec())
            .with_context(|| format!("launch J-Deck executable {}", self.deck_bin.display()))
    }
}
