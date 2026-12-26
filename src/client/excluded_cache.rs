//! Turns the local compile of an `exclude_crates` crate into an action cache entry, or says why it can't be one.
//!
//! The entry has to read as if a worker made it: every other checkout gets it, at whatever path it is in.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::client::classify::lexical_normalize;
use crate::client::rewrite::{
    PathMapping, parse_env_dep_line, rewrite_dep_info_paths, rewrite_stderr_with_rules,
};
use crate::path_leak::{contains_any, scan_metadata_for_worker_job_paths};
use crate::proto::{ActionResult, CANONICAL_PREFIX, ExecuteRequest, OutputFile};

const MAX_STDERR_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Upload {
    pub(crate) result: ActionResult,
    pub(crate) output_paths: HashMap<String, PathBuf>,
    /// The `.d` with canonical paths. Deleted on drop, so keep it until the upload is done.
    _dep_info: tempfile::NamedTempFile,
}

#[derive(Debug)]
pub(crate) enum Refused {
    /// It reads an environment variable the action key doesn't have. Once learned, the next compile has it.
    EnvNotInKey(String),
    Because(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::EnvNotInKey(key) => write!(f, "{key} is not part of the action key yet"),
            Refused::Because(why) => f.write_str(why),
        }
    }
}

impl From<anyhow::Error> for Refused {
    fn from(err: anyhow::Error) -> Self {
        Refused::Because(format!("{err:#}"))
    }
}

/// `inputs` maps the canonical path of every single file in the request to its digest, tree bundles unpacked.
pub(crate) fn prepare_upload(
    crate_name: &str,
    req: &ExecuteRequest,
    mapping: &PathMapping,
    cwd: &Path,
    inputs: &HashMap<String, String>,
    stderr: &[u8],
    compile_ms: u64,
) -> Result<Upload, Refused> {
    let refuse = |why: String| Err(Refused::Because(why));
    let rules = real_to_canonical(mapping);
    let rules: Vec<(&[u8], &[u8])> = rules
        .iter()
        .map(|(from, to)| (from.as_slice(), to.as_slice()))
        .collect();
    let roots = checkout_roots(mapping, cwd);

    let emits: HashSet<&str> = req
        .normalized_args
        .iter()
        .enumerate()
        .filter_map(|(i, arg)| match arg.strip_prefix("--emit") {
            Some("") => req.normalized_args.get(i + 1).map(String::as_str),
            Some(rest) => rest.strip_prefix('='),
            None => None,
        })
        .flat_map(|kinds| kinds.split(','))
        .collect();
    if !emits.contains("dep-info") {
        return refuse("no dep-info to check its inputs with".to_string());
    }

    let dep_name = format!("{crate_name}.d");
    let dep_path = real_output(mapping, &dep_name);
    let raw =
        std::fs::read(&dep_path).with_context(|| format!("reading {}", dep_path.display()))?;
    let dep_info = rewrite_dep_info_paths(&raw, &rules);
    check_dep_info(&raw, &dep_info, req, mapping, cwd, inputs)?;
    if contains_any(&dep_info, &roots) {
        return refuse("a path of this checkout is in its dep-info".to_string());
    }

    let stderr = rewrite_stderr_with_rules(stderr, &rules);
    if stderr.len() > MAX_STDERR_BYTES {
        return refuse("too many warnings to store".to_string());
    }
    if contains_any(&stderr, &roots) {
        return refuse("a path of this checkout is in its warnings".to_string());
    }

    let mut outputs = Vec::new();
    let mut output_paths = HashMap::new();
    let mut add = |rel_path: String, path: PathBuf, data: &[u8]| {
        let digest = blake3::hash(data).to_hex().to_string();
        output_paths.insert(digest.clone(), path);
        outputs.push(OutputFile {
            rel_path,
            digest,
            size_bytes: data.len() as u64,
            is_executable: false,
        });
    };
    for (kind, extension) in [("link", "rlib"), ("metadata", "rmeta")] {
        if !emits.contains(kind) {
            continue;
        }
        let name = format!("lib{crate_name}.{extension}");
        let path = real_output(mapping, &name);
        let data = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        // The same path as in a worker's result, but from this checkout: a constant made from
        // `env!("CARGO_MANIFEST_DIR")` ends up in the metadata, and the entry would hand it to every checkout.
        if contains_any(&data, &roots) || scan_metadata_for_worker_job_paths(&data).any() {
            return refuse(format!(
                "a path of this checkout is baked into its {extension}"
            ));
        }
        add(name, path, &data);
    }

    let mut dep_file = tempfile::NamedTempFile::new_in(&mapping.emit_root)
        .context("writing the canonical dep-info")?;
    dep_file
        .write_all(&dep_info)
        .and_then(|()| dep_file.flush())
        .context("writing the canonical dep-info")?;
    add(dep_name, dep_file.path().to_path_buf(), &dep_info);

    Ok(Upload {
        result: ActionResult {
            stderr,
            outputs,
            orig_compile_ms: compile_ms,
            ..Default::default()
        },
        output_paths,
        _dep_info: dep_file,
    })
}

fn real_output(mapping: &PathMapping, canonical_name: &str) -> PathBuf {
    mapping
        .emit_root
        .join(mapping.remap_emit_rel_path(Path::new(canonical_name)))
}

/// The reverse of [`PathMapping::replacement_pairs`], longest real path first.
fn real_to_canonical(mapping: &PathMapping) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut rules: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    // `src_root` has two canonical names in the workspace layout, and the env in the key uses this one.
    if let Some(dir) = &mapping.canonical_manifest_dir {
        let src_root = mapping.src_root.as_os_str().as_encoded_bytes().to_vec();
        rules.push((src_root, dir.clone().into_bytes()));
    }
    for (canonical, real) in mapping.replacement_pairs() {
        if !rules.iter().any(|(from, _)| *from == real) {
            rules.push((real, canonical));
        }
    }
    rules.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
    rules
}

fn checkout_roots(mapping: &PathMapping, cwd: &Path) -> Vec<Vec<u8>> {
    let mut roots: Vec<PathBuf> = [&mapping.src_root, &mapping.emit_root]
        .into_iter()
        .chain(mapping.out_dir_root.as_ref())
        .chain(mapping.dep_dirs.iter().map(|(_, dir)| dir))
        .cloned()
        .chain([lexical_normalize(cwd)])
        .collect();
    let resolved: Vec<PathBuf> = roots.iter().filter_map(|r| r.canonicalize().ok()).collect();
    roots.extend(resolved);
    roots.sort();
    // Sorted, so a folder comes right after the parent that already covers it.
    roots.dedup_by(|next, kept| next.starts_with(kept));
    roots
        .into_iter()
        .map(|root| root.as_os_str().as_encoded_bytes().to_vec())
        .collect()
}

/// A worker only has what is in the request, so there a file or variable that is missing from it fails the
/// compile. Here the compile finds it anyway, and the entry would stay the same after it changes.
fn check_dep_info(
    raw: &[u8],
    canonical: &[u8],
    req: &ExecuteRequest,
    mapping: &PathMapping,
    cwd: &Path,
    inputs: &HashMap<String, String>,
) -> Result<(), Refused> {
    for line in canonical.split(|&b| b == b'\n') {
        let Some(parsed) = parse_env_dep_line(line.trim_ascii_end()) else {
            continue;
        };
        let (key, value) = parsed?;
        let in_key = req.normalized_env.iter().find(|e| e.key == key);
        if in_key.map(|e| &e.value) != value.as_ref() {
            return Err(Refused::EnvNotInKey(key));
        }
    }

    let emit_prefix = format!("{CANONICAL_PREFIX}/emit/");
    for (raw_line, line) in raw
        .split(|&b| b == b'\n')
        .zip(canonical.split(|&b| b == b'\n'))
    {
        if raw_line.starts_with(b"#") {
            continue;
        }
        let raw_line = std::str::from_utf8(raw_line)
            .map_err(|_| Refused::Because("a source path is not UTF-8".to_string()))?;
        let Some((_, sources)) = raw_line.split_once(": ") else {
            continue;
        };
        if !line.starts_with(emit_prefix.as_bytes()) {
            return Err(Refused::Because(
                "its output folder is relative".to_string(),
            ));
        }
        for source in split_makefile_paths(sources) {
            let real = lexical_normalize(&cwd.join(&source));
            if !is_known_input(&real, mapping, inputs) {
                return Err(Refused::Because(format!(
                    "it reads {}, which is not part of the action key",
                    real.display()
                )));
            }
        }
    }
    Ok(())
}

fn is_known_input(real: &Path, mapping: &PathMapping, inputs: &HashMap<String, String>) -> bool {
    let under = |root: Option<&PathBuf>, prefix: &str| {
        let rel = real.strip_prefix(root?).ok()?.to_str()?;
        inputs.get(&format!("{prefix}{rel}"))
    };
    if under(mapping.out_dir_root.as_ref(), "out/").is_some()
        || under(Some(&mapping.src_root), "src/").is_some()
    {
        return true;
    }
    // The caller compares the crate's own files again after the compile, but not these.
    under(
        mapping.canonical_ws_root.as_ref(),
        crate::action_key::WS_EXTRA_PREFIX,
    )
    .is_some_and(|digest| {
        std::fs::read(real).is_ok_and(|data| blake3::hash(&data).to_hex().as_str() == digest)
    })
}

/// Paths of a rustc `.d` rule, where only spaces are escaped.
fn split_makefile_paths(list: &str) -> Vec<String> {
    let mut paths = vec![String::new()];
    let mut chars = list.trim_end().chars().peekable();
    while let Some(c) = chars.next() {
        let last = paths.last_mut().expect("starts with one path");
        match c {
            '\\' if chars.peek() == Some(&' ') => last.extend(chars.next()),
            ' ' => paths.push(String::new()),
            c => last.push(c),
        }
    }
    paths.retain(|p| !p.is_empty());
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::EnvVar;

    #[test]
    fn dep_info_may_only_name_what_is_in_the_action_key() {
        let cwd = Path::new("/home/me/my work");
        let mapping = PathMapping {
            src_root: cwd.join("heavy"),
            out_dir_root: Some(cwd.join("target/build/heavy/out")),
            emit_root: cwd.join("target/deps"),
            canonical_manifest_dir: Some("/__shardc__/ws/heavy".to_string()),
            canonical_ws_root: Some(cwd.to_path_buf()),
            dep_dirs: Vec::new(),
            native_dirs: Vec::new(),
            ws_manifest_host_path: None,
            clippy_conf_root: None,
            synthetic_clippy_conf_dir: None,
            emit_renames: Vec::new(),
        };
        let req = ExecuteRequest {
            normalized_env: vec![EnvVar {
                key: "CARGO_MANIFEST_DIR".to_string(),
                value: "/__shardc__/ws/heavy".to_string(),
            }],
            ..Default::default()
        };
        let inputs = HashMap::from([
            ("src/src/lib.rs".to_string(), String::new()),
            ("out/generated.rs".to_string(), String::new()),
        ]);
        let check = |target: &str, sources: &str, env: &str| {
            let raw = format!("{target}/heavy.d: {sources}\n\n{sources}:\n\n{env}\n");
            let rules = real_to_canonical(&mapping);
            let rules: Vec<(&[u8], &[u8])> = rules
                .iter()
                .map(|(from, to)| (from.as_slice(), to.as_slice()))
                .collect();
            let canonical = rewrite_dep_info_paths(raw.as_bytes(), &rules);
            check_dep_info(raw.as_bytes(), &canonical, &req, &mapping, cwd, &inputs)
                .map_err(|why| why.to_string())
        };
        let deps = r"/home/me/my\ work/target/deps";
        let known = r"heavy/src/lib.rs /home/me/my\ work/target/build/heavy/out/generated.rs";
        let manifest_env = "# env-dep:CARGO_MANIFEST_DIR=/home/me/my work/heavy";

        check(deps, known, manifest_env).unwrap();
        check(deps, known, "# env-dep:NOT_SET").unwrap();
        for (target, sources, env, why) in [
            ("target/deps", known, "", "output folder is relative"),
            (
                deps,
                "heavy/src/untracked.rs",
                "",
                "untracked.rs, which is not part of",
            ),
            (
                deps,
                "/etc/hostname",
                "",
                "/etc/hostname, which is not part of",
            ),
            (deps, known, "# env-dep:MODE=fast", "MODE is not part of"),
            (
                deps,
                known,
                "# env-dep:CARGO_MANIFEST_DIR=/elsewhere",
                "CARGO_MANIFEST_DIR is not",
            ),
        ] {
            let refused = check(target, sources, env).unwrap_err();
            assert!(refused.contains(why), "{refused}");
        }
    }
}
