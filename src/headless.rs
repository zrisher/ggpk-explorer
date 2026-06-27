//! Headless batch export of PoE2 `.dat` tables to JSON, driven entirely from
//! the command line (no GUI). Added on top of upstream ggpk-explorer so the
//! `data-extractor` package can extract game data straight from a local
//! Steam Bundles2 install.
//!
//! Usage:
//!   ggpk-explorer export-dat --bundles2 <DIR> --out <DIR> [--schema <FILE>]
//!
//! - `--bundles2`  Path to the `Bundles2/` directory inside the PoE2 install.
//! - `--out`       Directory to write JSON tables into (created if missing).
//! - `--schema`    Path to `schema.min.json` (poe-tool-dev/dat-schema). If
//!                 omitted, it is downloaded from the dat-schema latest release
//!                 into `<out>/schema.min.json` and reused on later runs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::bundles::bundle::Bundle;
use crate::bundles::index::Index as BundleIndex;
use crate::bundles::steam::SteamBundleLoader;
use crate::dat::schema::Schema;
use crate::export::{run_export, ExportStatus};
use crate::ui::export_window::{
    AudioFormat, DataFormat, ExportSettings, PsgFormat, TextureFormat,
};

const SCHEMA_URL: &str =
    "https://github.com/poe-tool-dev/dat-schema/releases/latest/download/schema.min.json";

/// Default Steam install path for PoE2 on Windows.
const DEFAULT_BUNDLES2: &str =
    r"C:\Program Files (x86)\Steam\steamapps\common\Path of Exile 2\Bundles2";

struct Args {
    bundles2: PathBuf,
    out: PathBuf,
    schema: Option<PathBuf>,
    all_langs: bool,
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let mut bundles2: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut schema: Option<PathBuf> = None;
    let mut all_langs = false;

    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].as_str();
        let take_val = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            argv.get(*i)
                .cloned()
                .ok_or_else(|| format!("missing value for {}", a))
        };
        match a {
            "--bundles2" | "-b" => bundles2 = Some(PathBuf::from(take_val(&mut i)?)),
            "--out" | "-o" => out = Some(PathBuf::from(take_val(&mut i)?)),
            "--schema" | "-s" => schema = Some(PathBuf::from(take_val(&mut i)?)),
            "--all-langs" => all_langs = true,
            "--help" | "-h" => return Err(usage()),
            other => return Err(format!("unknown argument: {}\n\n{}", other, usage())),
        }
        i += 1;
    }

    // Env fallbacks then hardcoded default for the install path.
    let bundles2 = bundles2
        .or_else(|| std::env::var_os("POE2_BUNDLES2").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_BUNDLES2));
    let out = out
        .or_else(|| std::env::var_os("POE2_OUT").map(PathBuf::from))
        .ok_or_else(|| format!("--out is required\n\n{}", usage()))?;

    Ok(Args {
        bundles2,
        out,
        schema,
        all_langs,
    })
}

fn usage() -> String {
    format!(
        "ggpk-explorer export-dat --out <DIR> [--bundles2 <DIR>] [--schema <FILE>]\n\
         \n\
         --bundles2, -b   Path to the Bundles2/ directory (default: env POE2_BUNDLES2 or\n\
         \x20                 {default})\n\
         --out, -o        Output directory for JSON tables (or env POE2_OUT)\n\
         --schema, -s     Path to schema.min.json (downloaded if omitted)\n\
         --all-langs      Also export localized (translated) table copies\n\
         \x20                 (default: skip them — they balloon output to multiple GB)",
        default = DEFAULT_BUNDLES2
    )
}

/// Loads the schema, building/refreshing a local cache under `<out>` if no
/// explicit `--schema` path was given.
fn load_schema(out_dir: &Path, explicit: Option<&Path>) -> Result<Schema, String> {
    let path = match explicit {
        Some(p) => p.to_path_buf(),
        None => {
            let cached = out_dir.join("schema.min.json");
            if !cached.exists() {
                println!("Downloading dat schema from {}", SCHEMA_URL);
                let bytes = reqwest::blocking::get(SCHEMA_URL)
                    .and_then(|r| r.error_for_status())
                    .and_then(|r| r.bytes())
                    .map_err(|e| format!("failed to download schema: {}", e))?;
                std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
                std::fs::write(&cached, &bytes)
                    .map_err(|e| format!("failed to write schema cache: {}", e))?;
            }
            cached
        }
    };

    let data = std::fs::read(&path)
        .map_err(|e| format!("failed to read schema {}: {}", path.display(), e))?;
    let value: serde_json::Value =
        serde_json::from_slice(&data).map_err(|e| format!("schema is not valid JSON: {}", e))?;
    let schema: Schema = serde_json::from_value(value)
        .map_err(|e| format!("failed to parse schema structure: {}", e))?;
    println!(
        "Schema loaded: {} tables (version {})",
        schema.tables.len(),
        schema.version
    );
    Ok(schema)
}

/// Builds the bundle index from a Steam `Bundles2/_.index.bin`.
fn build_index(loader: &SteamBundleLoader) -> Result<BundleIndex, String> {
    let index_bytes = loader
        .load_index_bytes()
        .map_err(|e| format!("failed to read _.index.bin: {}", e))?;
    let mut cursor = std::io::Cursor::new(&index_bytes);
    let bundle = Bundle::read_header(&mut cursor)
        .map_err(|e| format!("failed to read index bundle header: {}", e))?;
    let decompressed = bundle
        .decompress(&mut cursor)
        .map_err(|e| format!("failed to decompress index bundle: {}", e))?;
    BundleIndex::read(&decompressed).map_err(|e| format!("failed to parse index: {}", e))
}

pub fn run(argv: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args(argv)?;

    if !args.bundles2.is_dir() {
        return Err(format!(
            "Bundles2 directory not found: {}",
            args.bundles2.display()
        )
        .into());
    }
    std::fs::create_dir_all(&args.out)?;

    println!("Bundles2: {}", args.bundles2.display());
    println!("Output:   {}", args.out.display());

    let schema = load_schema(&args.out, args.schema.as_deref())?;

    let loader = SteamBundleLoader::new(args.bundles2.clone());
    let index = build_index(&loader)?;
    println!(
        "Index: {} bundles, {} files",
        index.bundles.len(),
        index.files.len()
    );

    // Select every .dat table under data/ (the relational game tables live here).
    // The canonical tables sit directly under `data/` and `data/balance/`.
    // Each game language ships a full translated copy of the text-bearing tables
    // under a language subfolder (data/french/, data/balance/german/, ...); those
    // are duplicates of the same rows with localized strings and balloon the
    // output to multiple GB, so they are skipped by default. Pass --all-langs
    // to include them.
    const LANG_DIRS: &[&str] = &[
        "french",
        "german",
        "japanese",
        "korean",
        "portuguese",
        "russian",
        "spanish",
        "thai",
        "traditional chinese",
        "simplified chinese",
        "traditional",
        "chinese",
    ];

    let mut hashes: Vec<u64> = Vec::new();
    let mut table_count = 0usize;
    let mut skipped_lang = 0usize;
    for (hash, file) in index.files.iter() {
        let p = file.path.to_ascii_lowercase();
        if !p.starts_with("data/") {
            continue;
        }
        let is_dat = p.ends_with(".dat")
            || p.ends_with(".dat64")
            || p.ends_with(".datc64")
            || p.ends_with(".datl")
            || p.ends_with(".datl64");
        if !is_dat {
            continue;
        }
        // Skip localized duplicates unless --all-langs was given.
        if !args.all_langs
            && p.split('/')
                .any(|seg| LANG_DIRS.iter().any(|l| seg == *l))
        {
            skipped_lang += 1;
            continue;
        }
        hashes.push(*hash);
        table_count += 1;
    }
    if skipped_lang > 0 {
        println!(
            "Skipping {} localized table copies (use --all-langs to include them)",
            skipped_lang
        );
    }
    if hashes.is_empty() {
        return Err("no .dat tables found under data/ in the index".into());
    }
    println!("Found {} .dat tables under data/", table_count);

    let settings = ExportSettings {
        texture_format: TextureFormat::OriginalDds,
        audio_format: AudioFormat::Original,
        data_format: DataFormat::Json,
        psg_format: PsgFormat::Json,
        recursive: true,
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let index = Arc::new(index);

    // run_export spawns its own worker threads and blocks until done.
    run_export(
        hashes,
        None,            // no GGPK reader (Steam Bundles2 source)
        Some(index),     // bundle index
        settings,
        args.out.clone(),
        None,            // no CDN loader (everything is local)
        Some(loader),    // Steam bundle loader
        Some(schema),
        tx,
        None,
    );

    let mut exported = 0usize;
    let mut errors = 0usize;
    while let Ok(status) = rx.recv() {
        match status {
            ExportStatus::Complete {
                count,
                errors: err,
                message,
            } => {
                exported = count;
                errors = err;
                println!("{}", message);
                break;
            }
            ExportStatus::Error(e) => {
                eprintln!("Export error: {}", e);
            }
            ExportStatus::Progress { .. } => {}
        }
    }

    println!(
        "Done. Exported {} files ({} errors). JSON tables under {}",
        exported,
        errors,
        args.out.join("data").display()
    );
    if exported == 0 {
        return Err("export produced no files".into());
    }
    Ok(())
}
