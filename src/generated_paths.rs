//! Build scripts often write `.rs` files into `OUT_DIR` that pull in crate sources by absolute path
//! (`#[path = "/home/me/crate/src/a.rs"] mod a;`). A worker has those sources in its sandbox, not at
//! that path. The client sends such files with the canonical source root in place of its own, and a
//! worker without a mount namespace swaps in the sandbox path before it runs rustc.
//!
//! Only references rustc resolves while compiling are changed. A plain string literal with the same
//! path stays as it is, because it ends up in the compiled program.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

const REFERENCES: [&str; 4] = [
    "#[path = \"",
    "include!(\"",
    "include_str!(\"",
    "include_bytes!(\"",
];

/// The canonical path of the crate sources, as `OUT_DIR` files sent by a client name it.
pub fn canonical_src_root() -> PathBuf {
    Path::new(crate::proto::CANONICAL_PREFIX).join("src")
}

/// `text` with every compile-time reference below `from` moved to `to`, or `None` if there is none.
fn retarget(text: &str, from: &str, to: &str) -> Option<String> {
    let mut out = text.to_string();
    for reference in REFERENCES {
        let needle = format!("{reference}{from}/");
        if out.contains(&needle) {
            out = out.replace(&needle, &format!("{reference}{to}/"));
        }
    }
    (out != text).then_some(out)
}

/// The `.rs` files below `dir` that change, with their new text. Files that are not UTF-8 are skipped.
fn retargeted_files(dir: &Path, from: &Path, to: &Path) -> io::Result<Vec<(PathBuf, String)>> {
    let (Some(from), Some(to)) = (from.to_str(), to.to_str()) else {
        return Ok(Vec::new());
    };
    let mut changed = Vec::new();
    for entry in WalkDir::new(dir).sort_by_file_name() {
        let entry = entry.map_err(io::Error::from)?;
        if !entry.file_type().is_file() || entry.path().extension().is_none_or(|e| e != "rs") {
            continue;
        }
        if let Ok(text) = String::from_utf8(fs::read(entry.path())?)
            && let Some(text) = retarget(&text, from, to)
        {
            changed.push((entry.into_path(), text));
        }
    }
    Ok(changed)
}

/// Client side: a copy of `out_dir` whose generated files name the canonical source root, or `None`
/// when no file needs it. The copy sits next to `out_dir`, so `cargo clean` removes it, and its name
/// is a hash of its contents, so repeated builds reuse it.
pub fn portable_out_dir(out_dir: &Path, src_root: &Path) -> io::Result<Option<PathBuf>> {
    let changed = retargeted_files(out_dir, src_root, &canonical_src_root())?;
    let Some(parent) = out_dir.parent().filter(|_| !changed.is_empty()) else {
        return Ok(None);
    };
    let mut hasher = blake3::Hasher::new();
    let mut entries = Vec::new();
    for entry in WalkDir::new(out_dir).min_depth(1).sort_by_file_name() {
        let entry = entry.map_err(io::Error::from)?;
        let rel = entry
            .path()
            .strip_prefix(out_dir)
            .map_err(io::Error::other)?;
        let meta = entry.metadata().map_err(io::Error::from)?;
        hasher.update(format!("{rel:?} {} {:?}\n", meta.len(), meta.modified()?).as_bytes());
        entries.push((rel.to_path_buf(), entry.file_type()));
    }
    for (_, text) in &changed {
        hasher.update(text.as_bytes());
    }
    let dest = parent.join(format!("shardc-out-{}", &hasher.finalize().to_hex()[..16]));
    if dest.is_dir() {
        return Ok(Some(dest));
    }
    let staging = tempfile::Builder::new()
        .prefix(".shardc-out-")
        .tempdir_in(parent)?;
    let root = staging.path().join("out");
    fs::create_dir(&root)?;
    for (rel, file_type) in entries {
        let (from, to) = (out_dir.join(&rel), root.join(&rel));
        if file_type.is_dir() {
            fs::create_dir(&to)?;
        } else if file_type.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
            #[cfg(not(unix))]
            fs::copy(&from, &to)?;
        } else if let Some((_, text)) = changed.iter().find(|(path, _)| *path == from) {
            fs::write(&to, text)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    // A parallel compile of the same crate may have put the same copy there first.
    match fs::rename(&root, &dest) {
        Err(e) if !dest.is_dir() => Err(e),
        _ => Ok(Some(dest)),
    }
}

/// Worker side: points the generated files in a sandbox at its real source directory. The files may
/// be hard links into the worker cache, so each one is replaced and never written in place.
pub fn localize_out_dir(job_dir: &Path) -> io::Result<()> {
    let out_dir = job_dir.join("out");
    if !out_dir.is_dir() {
        return Ok(());
    }
    for (path, text) in retargeted_files(&out_dir, &canonical_src_root(), &job_dir.join("src"))? {
        fs::remove_file(&path)?;
        fs::write(&path, text)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_paths_survive_the_round_trip_and_spare_the_cache() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src_root = tmp.path().join("client/crate");
        let out = tmp.path().join("target/build/x/out");
        fs::create_dir_all(out.join("sub")).unwrap();
        let src = src_root.display();
        let generated = format!(
            "#[path = \"{src}/src/a.rs\"]\nmod a;\nconst S: &str = include_str!(\"{src}/b.txt\");\nconst DIR: &str = \"{src}/assets\";\n#[path = \"{src}-other/c.rs\"]\nmod c;\n"
        );
        fs::write(out.join("sub/gen.rs"), &generated).unwrap();
        fs::write(out.join("data.bin"), [0xff, 0x00]).unwrap();

        let sent = portable_out_dir(&out, &src_root).unwrap().unwrap();
        assert_eq!(portable_out_dir(&out, &src_root).unwrap().unwrap(), sent);
        let text = fs::read_to_string(sent.join("sub/gen.rs")).unwrap();
        assert!(text.contains("#[path = \"/__shardc__/src/src/a.rs\"]"));
        assert!(text.contains("include_str!(\"/__shardc__/src/b.txt\")"));
        assert!(text.contains(&format!("const DIR: &str = \"{src}/assets\"")));
        assert!(text.contains(&format!("#[path = \"{src}-other/c.rs\"]")));
        assert_eq!(fs::read(sent.join("data.bin")).unwrap(), [0xff, 0x00]);
        assert_eq!(
            fs::read_to_string(out.join("sub/gen.rs")).unwrap(),
            generated
        );

        let job = tmp.path().join("job");
        fs::create_dir_all(job.join("out")).unwrap();
        fs::hard_link(sent.join("sub/gen.rs"), job.join("out/gen.rs")).unwrap();
        localize_out_dir(&job).unwrap();
        let local = fs::read_to_string(job.join("out/gen.rs")).unwrap();
        assert!(local.contains(&format!("#[path = \"{}/src/src/a.rs\"]", job.display())));
        assert_eq!(fs::read_to_string(sent.join("sub/gen.rs")).unwrap(), text);
    }

    #[test]
    fn out_dir_without_source_references_is_sent_as_it_is() {
        let tmp = tempfile::TempDir::new().unwrap();
        fs::write(
            tmp.path().join("gen.rs"),
            "const DIR: &str = \"/client/crate/x\";",
        )
        .unwrap();
        assert!(
            portable_out_dir(tmp.path(), Path::new("/client/crate"))
                .unwrap()
                .is_none()
        );
    }
}
