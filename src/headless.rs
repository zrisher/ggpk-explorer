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
//! - `--tables`    Comma-separated list of table names (case-insensitive) to
//!                 export. When given, only those tables are written.
//! - `--exclude`   Comma-separated list of table names (case-insensitive) to
//!                 skip (e.g. the multi-GB `monstervarieties`). Applied after
//!                 `--tables`, so a name in both is excluded.

use std::collections::HashSet;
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
    /// Lowercased table names to include. Empty = include all.
    tables: HashSet<String>,
    /// Lowercased table names to exclude. Applied after `tables`.
    exclude: HashSet<String>,
}

/// Splits a comma-separated `--tables`/`--exclude` value into a set of
/// trimmed, lowercased table names (so matching is case-insensitive).
fn parse_table_list(raw: &str, set: &mut HashSet<String>) {
    for name in raw.split(',') {
        let name = name.trim();
        if !name.is_empty() {
            set.insert(name.to_ascii_lowercase());
        }
    }
}

/// Renders a set of table names as a stable, comma-separated string for logging.
fn sorted_join(set: &HashSet<String>) -> String {
    let mut v: Vec<&str> = set.iter().map(|s| s.as_str()).collect();
    v.sort_unstable();
    v.join(", ")
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let mut bundles2: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut schema: Option<PathBuf> = None;
    let mut all_langs = false;
    let mut tables: HashSet<String> = HashSet::new();
    let mut exclude: HashSet<String> = HashSet::new();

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
            "--tables" | "-t" => parse_table_list(&take_val(&mut i)?, &mut tables),
            "--exclude" | "-x" => parse_table_list(&take_val(&mut i)?, &mut exclude),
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
        tables,
        exclude,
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
         --tables, -t     Comma-separated table names to export (case-insensitive,\n\
         \x20                 e.g. stats,mods,baseitemtypes). Default: all tables\n\
         --exclude, -x    Comma-separated table names to skip (case-insensitive,\n\
         \x20                 e.g. monstervarieties). Applied after --tables\n\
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

    if !args.tables.is_empty() {
        println!("Including only tables: {}", sorted_join(&args.tables));
    }
    if !args.exclude.is_empty() {
        println!("Excluding tables: {}", sorted_join(&args.exclude));
    }

    let mut hashes: Vec<u64> = Vec::new();
    let mut table_count = 0usize;
    let mut skipped_lang = 0usize;
    let mut skipped_filter = 0usize;
    let mut matched: HashSet<String> = HashSet::new();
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
        // Apply the --tables/--exclude name filters on the table stem
        // (filename without directory or extension), e.g. "data/stats.datc64"
        // -> "stats". Matching is case-insensitive (p is already lowercased).
        let stem = Path::new(&p)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !args.tables.is_empty() && !args.tables.contains(stem) {
            skipped_filter += 1;
            continue;
        }
        if args.exclude.contains(stem) {
            skipped_filter += 1;
            continue;
        }
        if !args.tables.is_empty() {
            matched.insert(stem.to_string());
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
    if skipped_filter > 0 {
        println!(
            "Skipping {} tables filtered out by --tables/--exclude",
            skipped_filter
        );
    }
    // Warn about names requested via --tables that matched no table in the index
    // (likely a typo), so a silent empty/partial export is easier to debug.
    if !args.tables.is_empty() {
        let missing: Vec<&str> = args
            .tables
            .iter()
            .filter(|t| !matched.contains(*t))
            .map(|s| s.as_str())
            .collect();
        if !missing.is_empty() {
            let mut missing = missing;
            missing.sort_unstable();
            eprintln!(
                "Warning: requested tables not found in index: {}",
                missing.join(", ")
            );
        }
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

// ---------------------------------------------------------------------------
// extract-files: pull raw (non-.dat) bundle files out of the install verbatim.
// ---------------------------------------------------------------------------

struct ExtractArgs {
    bundles2: PathBuf,
    out: PathBuf,
    /// Explicit virtual paths requested (e.g. Metadata/StatDescriptions/stat_descriptions.txt).
    /// Each MUST resolve to a file or the command errors out.
    paths: Vec<String>,
    /// Virtual-path prefixes; every index entry whose path starts with one of
    /// these (case-insensitive) is extracted. A prefix matching nothing is only
    /// a warning, not an error.
    prefixes: Vec<String>,
    /// When set, list (to stderr) every index path containing this substring
    /// (case-insensitive) and exit without extracting. A discovery aid.
    list: Option<String>,
}

fn extract_usage() -> String {
    format!(
        "ggpk-explorer extract-files --out <DIR> [--bundles2 <DIR>] <PATH>... \\\n\
         \x20   [--path <P>]... [--prefix <P>]...\n\
         \n\
         Extracts raw files from the PoE2 Bundles2 install, writing the bytes\n\
         verbatim (no transcoding) to <out>/<virtual path>.\n\
         \n\
         --bundles2, -b   Path to the Bundles2/ directory (default: env POE2_BUNDLES2 or\n\
         \x20                 {default})\n\
         --out, -o        Output directory for extracted files (or env POE2_OUT)\n\
         --path <P>       A virtual path to extract (repeatable). Bare positional\n\
         \x20                 arguments are treated the same way.\n\
         --prefix <P>     Extract every index entry whose virtual path starts with\n\
         \x20                 <P> (case-insensitive, repeatable).\n\
         --list <SUB>     List every index path containing <SUB> (case-insensitive)\n\
         \x20                 and exit without extracting. Discovery aid.\n\
         \n\
         Example:\n\
         \x20 ggpk-explorer extract-files --out ./raw \\\n\
         \x20     Metadata/StatDescriptions/stat_descriptions.txt",
        default = DEFAULT_BUNDLES2
    )
}

fn parse_extract_args(argv: &[String]) -> Result<ExtractArgs, String> {
    let mut bundles2: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut paths: Vec<String> = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();
    let mut list: Option<String> = None;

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
            "--path" | "-p" => paths.push(take_val(&mut i)?),
            "--prefix" => prefixes.push(take_val(&mut i)?),
            "--list" => list = Some(take_val(&mut i)?),
            "--help" | "-h" => return Err(extract_usage()),
            other if other.starts_with('-') => {
                return Err(format!("unknown argument: {}\n\n{}", other, extract_usage()))
            }
            // Bare positional: treat as a virtual path to extract.
            other => paths.push(other.to_string()),
        }
        i += 1;
    }

    let bundles2 = bundles2
        .or_else(|| std::env::var_os("POE2_BUNDLES2").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_BUNDLES2));
    // --list is a discovery mode that never writes; --out is then irrelevant.
    let out = if list.is_some() {
        out.unwrap_or_default()
    } else {
        out.or_else(|| std::env::var_os("POE2_OUT").map(PathBuf::from))
            .ok_or_else(|| format!("--out is required\n\n{}", extract_usage()))?
    };

    if list.is_none() && paths.is_empty() && prefixes.is_empty() {
        return Err(format!(
            "at least one path or --prefix is required\n\n{}",
            extract_usage()
        ));
    }

    Ok(ExtractArgs {
        bundles2,
        out,
        paths,
        prefixes,
        list,
    })
}

/// Reads one file's raw bytes from its owning bundle in a Steam Bundles2 install
/// and returns them decompressed. Mirrors the GUI's `extract_bundle_file_sync`
/// but for the Steam (non-GGPK) source only.
fn read_file_bytes(
    file: &crate::bundles::index::FileInfo,
    index: &BundleIndex,
    loader: &SteamBundleLoader,
) -> Result<Vec<u8>, String> {
    let bundle_info = index
        .bundles
        .get(file.bundle_index as usize)
        .ok_or_else(|| format!("bundle index {} out of range", file.bundle_index))?;
    let raw = loader
        .fetch_bundle(&bundle_info.name)
        .map_err(|e| format!("failed to read bundle {}: {}", bundle_info.name, e))?;
    let mut cursor = std::io::Cursor::new(raw);
    let header = Bundle::read_header(&mut cursor)
        .map_err(|e| format!("failed to read bundle header for {}: {}", bundle_info.name, e))?;
    let data = header
        .decompress(&mut cursor)
        .map_err(|e| format!("failed to decompress bundle {}: {}", bundle_info.name, e))?;
    let start = file.file_offset as usize;
    let end = start + file.file_size as usize;
    if end > data.len() {
        return Err(format!(
            "file slice {}..{} out of range (bundle {} has {} bytes)",
            start,
            end,
            bundle_info.name,
            data.len()
        ));
    }
    Ok(data[start..end].to_vec())
}

pub fn run_extract_files(argv: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_extract_args(argv)?;

    if !args.bundles2.is_dir() {
        return Err(format!(
            "Bundles2 directory not found: {}",
            args.bundles2.display()
        )
        .into());
    }
    eprintln!("Bundles2: {}", args.bundles2.display());

    let loader = SteamBundleLoader::new(args.bundles2.clone());
    let index = build_index(&loader)?;
    eprintln!(
        "Index: {} bundles, {} files",
        index.bundles.len(),
        index.files.len()
    );

    // Discovery mode: print matching paths and exit, no extraction.
    if let Some(sub) = &args.list {
        let needle = sub.replace('\\', "/").to_ascii_lowercase();
        let mut hits: Vec<&str> = index
            .files
            .values()
            .map(|f| f.path.as_str())
            .filter(|p| p.to_ascii_lowercase().contains(&needle))
            .collect();
        hits.sort_unstable();
        for p in &hits {
            eprintln!("{}", p);
        }
        eprintln!("{} path(s) contain {:?}", hits.len(), sub);
        return Ok(());
    }

    std::fs::create_dir_all(&args.out)?;
    eprintln!("Output:   {}", args.out.display());

    // Index paths may carry arbitrary casing; build a lowercase lookup so
    // explicit-path and prefix matching are both case-insensitive.
    // Maps lowercase virtual path -> file hash key.
    let mut by_lower: std::collections::HashMap<String, u64> =
        std::collections::HashMap::with_capacity(index.files.len());
    for (hash, file) in index.files.iter() {
        if !file.path.is_empty() {
            by_lower.insert(file.path.to_ascii_lowercase(), *hash);
        }
    }

    // Collect the set of file hashes to extract. Use an ordered de-dup so a
    // file requested both explicitly and via a prefix is written once.
    let mut to_extract: Vec<u64> = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    let mut missing_explicit: Vec<String> = Vec::new();

    for req in &args.paths {
        // Normalize separators so callers can use either '/' or '\\'.
        let lower = req.replace('\\', "/").to_ascii_lowercase();
        match by_lower.get(&lower) {
            Some(hash) => {
                if seen.insert(*hash) {
                    to_extract.push(*hash);
                }
            }
            None => missing_explicit.push(req.clone()),
        }
    }

    let mut prefix_matched = 0usize;
    for pre in &args.prefixes {
        let lower_pre = pre.replace('\\', "/").to_ascii_lowercase();
        let mut this_prefix = 0usize;
        for (lower_path, hash) in by_lower.iter() {
            if lower_path.starts_with(&lower_pre) {
                this_prefix += 1;
                if seen.insert(*hash) {
                    to_extract.push(*hash);
                }
            }
        }
        if this_prefix == 0 {
            eprintln!("Warning: prefix matched no files: {}", pre);
        }
        prefix_matched += this_prefix;
    }

    if !missing_explicit.is_empty() {
        return Err(format!(
            "requested path(s) not found in index: {}",
            missing_explicit.join(", ")
        )
        .into());
    }

    if to_extract.is_empty() {
        return Err("no files matched the requested paths/prefixes".into());
    }

    let mut extracted = 0usize;
    let mut total_bytes: u64 = 0;
    for hash in &to_extract {
        let file = index
            .files
            .get(hash)
            .ok_or_else(|| format!("internal: file hash {:#x} vanished from index", hash))?;
        let bytes = read_file_bytes(file, &index, &loader)?;

        // Preserve the virtual subpath under <out>. The index stores forward
        // slashes; map them to native separators for the local filesystem.
        let rel = file.path.replace('\\', "/");
        let dest = args.out.join(PathBuf::from(&rel));
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {}", parent.display(), e))?;
        }
        std::fs::write(&dest, &bytes)
            .map_err(|e| format!("failed to write {}: {}", dest.display(), e))?;
        eprintln!("  extracted {} ({} bytes)", file.path, bytes.len());
        extracted += 1;
        total_bytes += bytes.len() as u64;
    }

    eprintln!(
        "Done. Extracted {} file(s), {} bytes total ({} via prefix). Output under {}",
        extracted,
        total_bytes,
        prefix_matched,
        args.out.display()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// export-texture: decode GGG `.dds` bundle textures and write them as PNG.
// Used by downstream packages that need passive-tree node icons and
// ascendancy background art as plain images.
// ---------------------------------------------------------------------------

struct TextureArgs {
    bundles2: PathBuf,
    out: PathBuf,
    /// Explicit virtual `.dds` paths requested (e.g.
    /// art/2dart/skillicons/passives/plusstrength.dds). Each MUST resolve to a
    /// file or the command errors out.
    paths: Vec<String>,
    /// Virtual-path prefixes; every `.dds` index entry whose path starts with
    /// one of these (case-insensitive) is converted. A prefix matching nothing
    /// is only a warning, not an error.
    prefixes: Vec<String>,
}

fn texture_usage() -> String {
    format!(
        "ggpk-explorer export-texture --out <DIR> [--bundles2 <DIR>] <PATH>... \\\n\
         \x20   [--path <P>]... [--prefix <P>]...\n\
         \n\
         Decodes GGG `.dds` textures from the PoE2 Bundles2 install and writes\n\
         each as a PNG to <out>/<virtual path with .dds replaced by .png>,\n\
         preserving the subpath. Only the top (full-size) mip is written.\n\
         \n\
         --bundles2, -b   Path to the Bundles2/ directory (default: env POE2_BUNDLES2 or\n\
         \x20                 {default})\n\
         --out, -o        Output directory for PNG textures (or env POE2_OUT)\n\
         --path <P>       A `.dds` virtual path to convert (repeatable). Bare\n\
         \x20                 positional arguments are treated the same way.\n\
         --prefix <P>     Convert every `.dds` index entry whose virtual path\n\
         \x20                 starts with <P> (case-insensitive, repeatable).\n\
         \n\
         Example:\n\
         \x20 ggpk-explorer export-texture --out ./png \\\n\
         \x20     art/2dart/skillicons/passives/plusstrength.dds",
        default = DEFAULT_BUNDLES2
    )
}

fn parse_texture_args(argv: &[String]) -> Result<TextureArgs, String> {
    let mut bundles2: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut paths: Vec<String> = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();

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
            "--path" | "-p" => paths.push(take_val(&mut i)?),
            "--prefix" => prefixes.push(take_val(&mut i)?),
            "--help" | "-h" => return Err(texture_usage()),
            other if other.starts_with('-') => {
                return Err(format!("unknown argument: {}\n\n{}", other, texture_usage()))
            }
            // Bare positional: treat as a virtual path to convert.
            other => paths.push(other.to_string()),
        }
        i += 1;
    }

    let bundles2 = bundles2
        .or_else(|| std::env::var_os("POE2_BUNDLES2").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_BUNDLES2));
    let out = out
        .or_else(|| std::env::var_os("POE2_OUT").map(PathBuf::from))
        .ok_or_else(|| format!("--out is required\n\n{}", texture_usage()))?;

    if paths.is_empty() && prefixes.is_empty() {
        return Err(format!(
            "at least one path or --prefix is required\n\n{}",
            texture_usage()
        ));
    }

    Ok(TextureArgs {
        bundles2,
        out,
        paths,
        prefixes,
    })
}

/// Decodes the raw bytes of a GGG `.dds` file (as stored in the bundle, with the
/// standard `DDS ` magic, including the DX10 extended-header / BC7 variant) into
/// an 8-bit RGBA image of the top mip. Mirrors the GUI's decode path in
/// `content_view.rs` / `export.rs`: `ddsfile` parses the header, `image_dds`
/// decompresses the BCn block data. Returns the DXGI/fourCC format string seen
/// (for logging) alongside the decoded image.
fn decode_dds_to_rgba(
    bytes: &[u8],
) -> Result<(image::RgbaImage, String), String> {
    let mut cursor = std::io::Cursor::new(bytes);
    let dds = ddsfile::Dds::read(&mut cursor).map_err(|e| format!("DDS header parse failed: {}", e))?;

    // Identify the on-disk format for the summary. PoE ships both classic
    // FourCC (DXT1/DXT3/DXT5 = BC1/BC2/BC3) and the DX10 extended header that
    // carries an explicit DXGI format (e.g. BC7_UNORM / BC7_UNORM_SRGB).
    let fmt = if let Some(dxgi) = dds.get_dxgi_format() {
        format!("DXGI:{:?}", dxgi)
    } else if let Some(d3d) = dds.get_d3d_format() {
        format!("D3D:{:?}", d3d)
    } else {
        "unknown".to_string()
    };

    let image = image_dds::image_from_dds(&dds, 0)
        .map_err(|e| format!("decode (image_dds) failed for {}: {}", fmt, e))?;
    Ok((image, fmt))
}

pub fn run_export_texture(argv: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_texture_args(argv)?;

    if !args.bundles2.is_dir() {
        return Err(format!(
            "Bundles2 directory not found: {}",
            args.bundles2.display()
        )
        .into());
    }
    eprintln!("Bundles2: {}", args.bundles2.display());

    let loader = SteamBundleLoader::new(args.bundles2.clone());
    let index = build_index(&loader)?;
    eprintln!(
        "Index: {} bundles, {} files",
        index.bundles.len(),
        index.files.len()
    );

    std::fs::create_dir_all(&args.out)?;
    eprintln!("Output:   {}", args.out.display());

    // Case-insensitive lookup of virtual path -> file hash (index paths carry
    // arbitrary casing), matching extract-files behaviour.
    let mut by_lower: std::collections::HashMap<String, u64> =
        std::collections::HashMap::with_capacity(index.files.len());
    for (hash, file) in index.files.iter() {
        if !file.path.is_empty() {
            by_lower.insert(file.path.to_ascii_lowercase(), *hash);
        }
    }

    // Collect the set of file hashes to convert (ordered de-dup).
    let mut to_convert: Vec<u64> = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    let mut missing_explicit: Vec<String> = Vec::new();

    for req in &args.paths {
        let lower = req.replace('\\', "/").to_ascii_lowercase();
        match by_lower.get(&lower) {
            Some(hash) => {
                if seen.insert(*hash) {
                    to_convert.push(*hash);
                }
            }
            None => missing_explicit.push(req.clone()),
        }
    }

    let mut prefix_matched = 0usize;
    for pre in &args.prefixes {
        let lower_pre = pre.replace('\\', "/").to_ascii_lowercase();
        let mut this_prefix = 0usize;
        for (lower_path, hash) in by_lower.iter() {
            // Only `.dds` entries are decodable textures; skip anything else
            // that happens to live under the prefix.
            if lower_path.starts_with(&lower_pre) && lower_path.ends_with(".dds") {
                this_prefix += 1;
                if seen.insert(*hash) {
                    to_convert.push(*hash);
                }
            }
        }
        if this_prefix == 0 {
            eprintln!("Warning: prefix matched no .dds files: {}", pre);
        }
        prefix_matched += this_prefix;
    }

    if !missing_explicit.is_empty() {
        return Err(format!(
            "requested path(s) not found in index: {}",
            missing_explicit.join(", ")
        )
        .into());
    }

    if to_convert.is_empty() {
        return Err("no .dds files matched the requested paths/prefixes".into());
    }

    let mut succeeded = 0usize;
    let mut failed = 0usize;
    // Distinct on-disk DDS formats encountered (for the summary line).
    let mut formats: HashSet<String> = HashSet::new();

    for hash in &to_convert {
        let file = index
            .files
            .get(hash)
            .ok_or_else(|| format!("internal: file hash {:#x} vanished from index", hash))?;

        // Skip (with a warning) anything that isn't a .dds — e.g. an explicit
        // path the caller mistyped to a non-texture file.
        if !file.path.to_ascii_lowercase().ends_with(".dds") {
            eprintln!("Warning: skipping non-.dds path: {}", file.path);
            failed += 1;
            continue;
        }

        let bytes = match read_file_bytes(file, &index, &loader) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("Warning: failed to read {}: {}", file.path, e);
                failed += 1;
                continue;
            }
        };

        let (image, fmt) = match decode_dds_to_rgba(&bytes) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("Warning: failed to decode {}: {}", file.path, e);
                failed += 1;
                continue;
            }
        };
        formats.insert(fmt.clone());

        // Destination mirrors the virtual subpath with .dds -> .png. The index
        // stores forward slashes; PathBuf maps them to native separators.
        let rel = file.path.replace('\\', "/");
        let dest = args.out.join(PathBuf::from(&rel)).with_extension("png");
        if let Some(parent) = dest.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                eprintln!("Warning: failed to create {}: {}", parent.display(), e);
                failed += 1;
                continue;
            }
        }
        let dyn_img = image::DynamicImage::ImageRgba8(image);
        if let Err(e) = dyn_img.save_with_format(&dest, image::ImageFormat::Png) {
            eprintln!("Warning: failed to write PNG {}: {}", dest.display(), e);
            failed += 1;
            continue;
        }
        eprintln!(
            "  {} -> {} ({}x{}, {})",
            file.path,
            dest.display(),
            dyn_img.width(),
            dyn_img.height(),
            fmt
        );
        succeeded += 1;
    }

    let mut fmt_list: Vec<&str> = formats.iter().map(|s| s.as_str()).collect();
    fmt_list.sort_unstable();
    eprintln!(
        "Done. Converted {} texture(s) to PNG, {} failed ({} matched via prefix). \
         DDS formats seen: [{}]. Output under {}",
        succeeded,
        failed,
        prefix_matched,
        fmt_list.join(", "),
        args.out.display()
    );

    if succeeded == 0 {
        return Err("no textures were successfully converted".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_table_list_trims_lowercases_and_drops_empties() {
        let mut set = HashSet::new();
        parse_table_list("Stats, MODS ,, BaseItemTypes ,", &mut set);
        assert_eq!(set.len(), 3);
        assert!(set.contains("stats"));
        assert!(set.contains("mods"));
        assert!(set.contains("baseitemtypes"));
    }

    #[test]
    fn parse_args_reads_tables_and_exclude_case_insensitively() {
        let argv = s(&[
            "--out",
            "out",
            "--tables",
            "Stats,Mods",
            "--exclude",
            "MonsterVarieties",
        ]);
        let args = parse_args(&argv).expect("parse");
        assert!(args.tables.contains("stats"));
        assert!(args.tables.contains("mods"));
        assert!(args.exclude.contains("monstervarieties"));
    }

    #[test]
    fn parse_args_defaults_to_no_filter() {
        let argv = s(&["--out", "out"]);
        let args = parse_args(&argv).expect("parse");
        assert!(args.tables.is_empty());
        assert!(args.exclude.is_empty());
    }

    #[test]
    fn parse_extract_args_collects_positionals_and_paths() {
        let argv = s(&[
            "--out",
            "out",
            "Metadata/StatDescriptions/stat_descriptions.txt",
            "--path",
            "Data/Foo.txt",
            "--prefix",
            "Metadata/StatDescriptions/",
        ]);
        let args = parse_extract_args(&argv).expect("parse");
        assert_eq!(args.paths.len(), 2);
        assert!(args
            .paths
            .contains(&"Metadata/StatDescriptions/stat_descriptions.txt".to_string()));
        assert!(args.paths.contains(&"Data/Foo.txt".to_string()));
        assert_eq!(args.prefixes, vec!["Metadata/StatDescriptions/".to_string()]);
    }

    #[test]
    fn parse_extract_args_requires_out() {
        let argv = s(&["some/path.txt"]);
        assert!(parse_extract_args(&argv).is_err());
    }

    #[test]
    fn parse_extract_args_requires_a_target() {
        let argv = s(&["--out", "out"]);
        assert!(parse_extract_args(&argv).is_err());
    }

    #[test]
    fn parse_texture_args_collects_positionals_paths_and_prefixes() {
        let argv = s(&[
            "--out",
            "out",
            "art/2dart/skillicons/passives/plusstrength.dds",
            "--path",
            "art/2dart/baseclassillustrations/InvokerAscendancy.dds",
            "--prefix",
            "art/2dart/skillicons/passives/",
        ]);
        let args = parse_texture_args(&argv).expect("parse");
        assert_eq!(args.paths.len(), 2);
        assert!(args
            .paths
            .contains(&"art/2dart/skillicons/passives/plusstrength.dds".to_string()));
        assert_eq!(
            args.prefixes,
            vec!["art/2dart/skillicons/passives/".to_string()]
        );
    }

    #[test]
    fn parse_texture_args_requires_out() {
        let argv = s(&["some/path.dds"]);
        assert!(parse_texture_args(&argv).is_err());
    }

    #[test]
    fn parse_texture_args_requires_a_target() {
        let argv = s(&["--out", "out"]);
        assert!(parse_texture_args(&argv).is_err());
    }
}
