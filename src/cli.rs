//! Headless scans. Neither the paths used for matching nor scanner diagnostics
//! are output. The CLI saves a key for IDs, never a list of paths.
use crate::labels;
use bytesize::ByteSize;
use disk_cleaner::{categories, scanner, tree::FileNode};
use serde_json::json;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

const HELP: &str = "\
Usage: disk-cleaner scan [PATH] [OPTIONS]

Scan locally without opening a window. PATH defaults to the current directory.
By default the report lists the largest immediate children, including hidden
items. Names are hidden unless enabled below or in local scan settings.

  --json                 Machine-readable output with sizes in bytes
  --session              Emit JSON, then reuse the scan for each line of flags
  --limit N              Maximum items, largest first (default 20)
  --inside ID            List children of a folder from a previous scan
  --candidates           Find non-overlapping tool and build folders to review
  --files                Find the largest individual files recursively
  --rust-names           Show project folder names for Rust projects and targets
  --private              Suppress all names, including configured exceptions
  --reveal ID[,ID...]    Include only those item names in this report
  --reveal-parent ID     Include the immediate parent name for that item
  -h, --help             Show this help

Keep PATH, mode and limit the same when revealing an item. IDs are local to
this user and scan root. The CLI saves a random ID key, never a path index.
Changing rank does not change an ID. This command never deletes files.
In a session, each line is a new query on the same snapshot. --private on
startup applies to every query. Close standard input to release the snapshot.
";

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Mode {
    #[default]
    Children,
    Candidates,
    Files,
}

#[derive(Default)]
struct Options {
    path: Option<PathBuf>,
    mode: Mode,
    limit: Option<usize>,
    inside: Option<String>,
    names: HashSet<String>,
    parents: HashSet<String>,
    rust_names: bool,
    private: bool,
    json: bool,
    session: bool,
}

fn parse_id(id: &str) -> Result<String> {
    if id.len() != 16 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Expected a 16-digit hexadecimal item ID.");
    }
    Ok(id.to_ascii_lowercase())
}

fn parse(mut args: impl Iterator<Item = OsString>, private: bool) -> Result<Options> {
    let mut opts = Options {
        private,
        ..Options::default()
    };
    let mut positional = false;
    while let Some(arg) = args.next() {
        let flag = if positional { None } else { arg.to_str() };
        match flag {
            Some("--") => positional = true,
            Some("--json") => opts.json = true,
            Some("--session") => {
                opts.session = true;
                opts.json = true;
            }
            Some("--private") => opts.private = true,
            Some("--rust-names") => opts.rust_names = true,
            Some("--limit") if opts.limit.is_none() => {
                let n = args
                    .next()
                    .and_then(|s| s.to_str()?.parse().ok())
                    .filter(|n| *n > 0);
                opts.limit = Some(n.ok_or("Expected a positive integer after --limit.")?);
            }
            Some("--inside") if opts.inside.is_none() => {
                opts.inside = Some(parse_id(
                    args.next()
                        .as_deref()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default(),
                )?);
            }
            Some("--reveal" | "--reveal-parent") => {
                let ids = if flag == Some("--reveal") {
                    &mut opts.names
                } else {
                    &mut opts.parents
                };
                let value = args.next().ok_or("Missing item ID.")?;
                for id in value.to_str().ok_or("Invalid item ID.")?.split(',') {
                    ids.insert(parse_id(id)?);
                }
            }
            Some("--candidates" | "--files") => {
                if opts.mode != Mode::Children {
                    return Err("Choose either --candidates or --files.");
                }
                opts.mode = if flag == Some("--files") {
                    Mode::Files
                } else {
                    Mode::Candidates
                };
            }
            Some(s) if s.starts_with('-') => {
                return Err("Unknown or repeated option. See disk-cleaner scan --help.");
            }
            _ if opts.path.is_none() => opts.path = Some(arg.into()),
            _ => return Err("Supply only one scan directory."),
        }
    }
    if opts.private && (opts.rust_names || !opts.names.is_empty() || !opts.parents.is_empty()) {
        return Err("Cannot combine --private with name disclosure options.");
    }
    Ok(opts)
}

fn data_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(dirs::data_local_dir);
    #[cfg(not(windows))]
    let base = dirs::data_local_dir();
    let base = base.ok_or("Cannot locate local application data.")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // sudo can preserve HOME. Don't create a root-owned key in a user's profile.
        if unsafe { libc::geteuid() } == 0
            && base
                .ancestors()
                .find_map(|p| p.metadata().ok())
                .is_some_and(|m| m.uid() != 0)
        {
            return Err("Run without sudo or use a separate root profile for scan IDs.");
        }
    }
    Ok(base.join("disk-cleaner"))
}

fn configured_rust_names(dir: &Path) -> bool {
    fs::read(dir.join("scan.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|config| config["rust_names"] == true)
}

// Create once, without replacing a key another process has just initialized.
// Never regenerate a damaged key silently or fall back to unkeyed path hashes.
fn local_key(dir: &Path) -> io::Result<[u8; 32]> {
    let path = dir.join("scan-id.key");
    if !path.try_exists()? {
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| io::ErrorKind::Other)?;
        file.write_all(&bytes)?;
        if let Err(err) = file.persist_noclobber(&path)
            && err.error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(err.error);
        }
    }
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_file() || meta.len() != 32 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    fs::read(path)?
        .try_into()
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

struct Ids([u8; 32]);

impl Ids {
    fn new(root: &Path, dir: &Path) -> Result<Self> {
        let secret = local_key(dir).map_err(|_| "Cannot access disk-cleaner/scan-id.key in local application data. Check its owner and private permissions.")?;
        Ok(Self(
            *blake3::keyed_hash(&secret, root.as_os_str().as_encoded_bytes()).as_bytes(),
        ))
    }

    fn id(&self, path: &Path) -> String {
        blake3::keyed_hash(&self.0, path.as_os_str().as_encoded_bytes()).to_hex()[..16].to_owned()
    }
}

// Only keep paths for the top N entries. Never build a second flat copy of
// the entire scan, which can include millions of files.
struct Entry<'a> {
    node: &'a FileNode,
    rust_target: bool,
}

type Top<'a> = BTreeMap<(Reverse<u64>, PathBuf), Entry<'a>>;

// Check only the scanned directory entries. Don't open project files or
// execute Cargo, and don't infer ownership from a distant ancestor.
fn has_cargo_manifest(node: &FileNode) -> bool {
    node.children()
        .iter()
        .any(|c| !c.is_dir() && c.name() == "Cargo.toml")
}

// A checkout can itself be called "build", "dist" or even "target".
// Look for candidates inside such projects instead of suggesting the whole tree.
fn is_project_root(node: &FileNode) -> bool {
    has_build_manifest(node) || node.children().iter().any(|child| child.name() == ".git")
}

fn has_build_manifest(node: &FileNode) -> bool {
    node.children().iter().any(|child| {
        !child.is_dir()
            && matches!(
                child.name(),
                "Cargo.toml"
                    | "package.json"
                    | "pyproject.toml"
                    | "go.mod"
                    | "pom.xml"
                    | "build.gradle"
                    | "build.gradle.kts"
                    | "CMakeLists.txt"
            )
    })
}

fn collect<'a>(
    node: &'a FileNode,
    path: &mut PathBuf,
    mode: Mode,
    limit: usize,
    top: &mut Top<'a>,
) -> usize {
    let mut matches = 0;
    let mut cargo = None;
    let mut project = None;
    for child in node.children() {
        if mode == Mode::Candidates && !child.is_dir() {
            continue;
        }
        path.push(child.name());
        if mode == Mode::Candidates && labels::installed_tree(path) {
            path.pop();
            continue;
        }
        let rust_target = mode != Mode::Files
            && child.is_dir()
            && (child.name() == "target" || child.name().starts_with("target-"))
            && *cargo.get_or_insert_with(|| has_cargo_manifest(node))
            && !is_project_root(child);
        let include = match mode {
            Mode::Children => true,
            Mode::Files => !child.is_dir(),
            Mode::Candidates if rust_target => true,
            Mode::Candidates => match labels::folder(path) {
                Some(hint) if !hint.review => false,
                Some(_) if child.name() == "node_modules" => {
                    node.children()
                        .iter()
                        .any(|c| !c.is_dir() && c.name() == "package.json")
                        && !is_project_root(child)
                }
                Some(_)
                    if !is_project_root(child)
                        && (!matches!(child.name(), "build" | "dist" | "target")
                            || *project.get_or_insert_with(|| has_build_manifest(node))) =>
                {
                    true
                }
                _ => {
                    matches += collect(child, path, mode, limit, top);
                    false
                }
            },
        };
        if include {
            matches += 1;
            let size = Reverse(child.size());
            if top.len() < limit
                || top.last_key_value().is_some_and(|((last, name), _)| {
                    (size, path.as_path()) < (*last, name.as_path())
                })
            {
                top.insert(
                    (size, path.clone()),
                    Entry {
                        node: child,
                        rust_target,
                    },
                );
                if top.len() > limit {
                    top.pop_last();
                }
            }
        } else if mode == Mode::Files {
            matches += collect(child, path, mode, limit, top);
        }
        path.pop();
    }
    matches
}

fn find_folder<'a>(
    node: &'a FileNode,
    path: &mut PathBuf,
    ids: &Ids,
    wanted: &str,
) -> Option<&'a FileNode> {
    if ids.id(path) == wanted {
        return Some(node);
    }
    for child in node.children().iter().filter(|c| c.is_dir()) {
        path.push(child.name());
        if let Some(found) = find_folder(child, path, ids, wanted) {
            return Some(found);
        }
        path.pop();
    }
    None
}

fn selected_name(path: &Path) -> Result<&str> {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.contains('\u{fffd}'))
        .ok_or("A requested name could not be represented. No names were returned.")
}

struct Scan {
    root: PathBuf,
    ids: Ids,
    tree: FileNode,
    read_errors: u64,
    rust_names: bool,
}

impl Scan {
    fn open(opts: &Options) -> Result<Self> {
        let supplied = opts.path.as_deref().unwrap_or(Path::new("."));
        let root = fs::canonicalize(supplied).map_err(|_| "Cannot open the scan directory.")?;
        #[cfg(windows)]
        let root = crate::dunce_simplified(&root);
        fs::read_dir(&root).map_err(|_| "Cannot read the scan directory.")?;
        let dir = data_dir()?;
        let ids = Ids::new(&root, &dir)?;
        let progress = Arc::new(scanner::ScanProgress::default());
        let tree = scanner::scan_directory(&root, progress.clone());
        Ok(Self {
            root,
            ids,
            tree,
            read_errors: progress.read_errors.load(Ordering::Relaxed),
            rust_names: !opts.private && configured_rust_names(&dir),
        })
    }
}

fn report(scan: &Scan, opts: &Options) -> Result<String> {
    let ids = &scan.ids;
    let rust_names = !opts.private && (opts.rust_names || scan.rust_names);
    let mut path = scan.root.clone();
    let scope = match &opts.inside {
        Some(wanted) => find_folder(&scan.tree, &mut path, ids, wanted)
            .ok_or("Directory ID not found. Rescan the same root.")?,
        None => &scan.tree,
    };
    let mut top = Top::new();
    let matches = if opts.mode == Mode::Candidates && path.ancestors().any(labels::installed_tree) {
        0
    } else {
        collect(
            scope,
            &mut path,
            opts.mode,
            opts.limit.unwrap_or(20),
            &mut top,
        )
    };

    let mut found = HashSet::new();
    let mut items = Vec::new();
    let mut text = format!(
        "Scanned {}  ·  showing {} of {matches}\n",
        ByteSize::b(scope.size()),
        top.len()
    );
    if scan.read_errors > 0 {
        writeln!(
            text,
            "Incomplete scan · {} read errors across the scan root",
            scan.read_errors
        )
        .unwrap();
    }
    for ((Reverse(bytes), path), Entry { node, rust_target }) in top {
        let id = ids.id(&path);
        if !found.insert(id.clone()) {
            return Err("Ambiguous item ID. No names were returned.");
        }
        let parent = path.parent().ok_or("Missing parent directory.")?;
        let (label, rust_project) = if rust_target {
            ("Rust build output", Some(parent))
        } else if node.is_dir() && has_cargo_manifest(node) {
            ("Rust project", Some(path.as_path()))
        } else if node.is_dir() {
            (
                labels::folder(&path).map_or("Folder", |hint| hint.label),
                None,
            )
        } else {
            (categories::categorize(node.name()).label(), None)
        };
        let parent_id = ids.id(parent);
        let kind = if node.is_dir() { "directory" } else { "file" };
        let mut item = json!({"id": id, "type": kind, "category": label, "bytes": bytes, "parent_id": parent_id});
        write!(text, "{id}  {:>11}  {label}", ByteSize::b(bytes)).unwrap();
        if node.is_dir() {
            item["children"] = json!(node.children().len());
        }
        if rust_names
            && let Some(project) = rust_project
            && let Ok(name) = selected_name(project)
        {
            item["rust_project"] = json!(name);
            write!(text, "  rust_project=\"{}\"", name.escape_debug()).unwrap();
        }
        for (key, requested, p) in [
            ("name", &opts.names, path.as_path()),
            ("parent", &opts.parents, parent),
        ] {
            if requested.contains(&id) {
                let name = selected_name(p)?;
                item[key] = json!(name);
                write!(text, "  {key}=\"{}\"", name.escape_debug()).unwrap();
            }
        }
        text.push('\n');
        items.push(item);
    }
    if !opts.names.is_subset(&found) || !opts.parents.is_subset(&found) {
        return Err(
            "Requested ID outside this report. Check the root, mode and limit. No names were returned.",
        );
    }
    if opts.json {
        let data = json!({
            "version": 1, "total_bytes": scope.size(), "read_errors": scan.read_errors, "matched": matches,
            "truncated": items.len() < matches, "items": items
        });
        Ok(format!("{data}\n"))
    } else {
        Ok(text)
    }
}

fn session_query(scan: &Scan, line: &str, private: bool) -> Result<String> {
    // Start fresh so disclosure options never carry over to another query.
    let mut opts = parse(line.split_ascii_whitespace().map(OsString::from), private)?;
    if opts.path.is_some() || opts.session {
        return Err("Session queries accept flags for the current scan only.");
    }
    opts.json = true;
    report(scan, &opts)
}

fn execute(opts: Options) -> Result<i32> {
    let scan = Scan::open(&opts)?;
    let mut out = io::stdout().lock();
    let mut send = |data: &str| out.write_all(data.as_bytes()).and_then(|()| out.flush());
    if let Err(err) = send(&report(&scan, &opts)?) {
        return Ok(i32::from(err.kind() != io::ErrorKind::BrokenPipe));
    }
    if opts.session {
        for line in io::stdin().lock().lines() {
            let line = line.map_err(|_| "Cannot read session input.")?;
            if line.trim().is_empty() {
                continue;
            }
            let output = session_query(&scan, &line, opts.private)
                .unwrap_or_else(|error| format!("{}\n", json!({"error": error})));
            if let Err(err) = send(&output) {
                return Ok(i32::from(err.kind() != io::ErrorKind::BrokenPipe));
            }
        }
    }
    Ok(0)
}

pub(super) fn run(args: impl Iterator<Item = OsString>) -> i32 {
    #[cfg(windows)]
    scanner::disable_fallback_logging();
    let args: Vec<_> = args.collect();
    let flags = || args.iter().take_while(|s| *s != "--");
    if flags().any(|s| s == "--help" || s == "-h") {
        print!("{HELP}");
        return 0;
    }
    let json_errors = flags().any(|s| s == "--json" || s == "--session");
    match parse(args.into_iter(), false).and_then(execute) {
        Ok(status) => status,
        Err(message) => {
            if json_errors {
                eprintln!("{}", json!({"error": message}));
            } else {
                eprintln!("{message}");
            }
            2
        }
    }
}
