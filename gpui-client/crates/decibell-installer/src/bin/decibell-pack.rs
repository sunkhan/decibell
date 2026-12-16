//! CLI tool that packs `decibell-setup.exe` + a staged release directory into a single
//! self-extracting Windows installer (`Decibell-<version>-x64-setup.exe`).
//!
//! Usage:
//!   decibell-pack --stub <decibell-setup.exe> --stage <stage_dir> --version <ver> --out <out.exe> [--level <1-22>]

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("decibell-pack: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let mut stub: Option<PathBuf> = None;
    let mut stage: Option<PathBuf> = None;
    let mut version: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut level: i32 = 19;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--stub" => stub = Some(PathBuf::from(args.next().context("--stub requires a value")?)),
            "--stage" => stage = Some(PathBuf::from(args.next().context("--stage requires a value")?)),
            "--version" => version = Some(args.next().context("--version requires a value")?),
            "--out" => out = Some(PathBuf::from(args.next().context("--out requires a value")?)),
            "--level" => {
                let raw = args.next().context("--level requires a value")?;
                level = raw.parse().context("--level must be an integer (1..=22)")?;
            }
            other => bail!("unknown argument: {other}"),
        }
    }

    let stub = stub.context("missing --stub")?;
    let stage = stage.context("missing --stage")?;
    let version = version.context("missing --version")?;
    let out = out.context("missing --out")?;

    let trailer = decibell_installer::payload::pack(&stub, &stage, &version, level, &out)?;
    let out_size = std::fs::metadata(&out)?.len();
    let ratio = if trailer.total_uncompressed_bytes > 0 {
        (trailer.payload_len as f64 / trailer.total_uncompressed_bytes as f64) * 100.0
    } else {
        0.0
    };
    println!(
        "decibell-pack: packed {} files ({:.2} MB -> {:.2} MB, {:.1}%) + {:.2} MB stub -> {} ({:.2} MB)",
        trailer.file_count,
        trailer.total_uncompressed_bytes as f64 / (1024.0 * 1024.0),
        trailer.payload_len as f64 / (1024.0 * 1024.0),
        ratio,
        trailer.payload_offset as f64 / (1024.0 * 1024.0),
        out.display(),
        out_size as f64 / (1024.0 * 1024.0),
    );
    Ok(())
}
