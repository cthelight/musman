//! End-to-end integration tests for the musman binary.
//!
//! These run the compiled binary against real trees on disk and check the
//! observable results: the exact set of files and directories, their
//! inodes (hard-link identity), exit codes and side effects. The source
//! trees follow the real-world shape `artist/album/song.ext` with albums
//! of one to a dozen or so songs, so the output trees have a high
//! directory-to-file ratio. A seeded randomized property test compares
//! musman against an independent expected-state builder, and a
//! differential test compares it against the legacy shell script.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rand::SeedableRng;
use rand::prelude::*;
use rand::rngs::SmallRng;

/// Managed format order used across the tests (first = best).
const FORMATS: &[&str] = &["flac", "mp3", "ogg"];

fn musman_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_musman"))
}

/// Run the binary, returning (exit code, stdout, stderr).
fn run(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(musman_bin())
        .args(args)
        .output()
        .expect("spawn musman");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Run the binary and require success.
fn run_ok(args: &[&str]) -> (String, String) {
    let (code, out, err) = run(args);
    assert_eq!(code, 0, "musman failed: stdout={out} stderr={err}");
    (out, err)
}

/// Create parents as needed and write a file.
fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// All regular files under `root`, as relative path -> absolute path.
fn list_files(root: &Path) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                stack.push(path);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(rel, path);
            }
        }
    }
    out
}

/// All directories under `root`, as sorted relative path strings
/// (the root itself is not included).
fn list_dirs(root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(rel);
                stack.push(path);
            }
        }
    }
    out
}

/// Every proper directory prefix of the given relative file paths.
fn expected_dirs(files: &BTreeMap<String, PathBuf>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for rel in files.keys() {
        let parts: Vec<&str> = rel.split('/').collect();
        let mut prefix = String::new();
        for part in parts.iter().take(parts.len() - 1) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            out.insert(prefix.clone());
        }
    }
    out
}

fn inode(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).unwrap().ino()
}

/// Snapshot every file under `root`: relative path -> (inode, contents).
fn snapshot(root: &Path) -> BTreeMap<String, (u64, Vec<u8>)> {
    list_files(root)
        .into_iter()
        .map(|(rel, path)| (rel, (inode(&path), fs::read(&path).unwrap())))
        .collect()
}

/// The deterministic source tree used by most tests
/// (`artist/album/song.ext` shape, one dotted title, a hidden directory
/// and some unmanaged files):
///
/// ```text
/// Artist/Album A/01 Intro.{flac,mp3,ogg}
/// Artist/Album A/02 Outro.{mp3,ogg}
/// Artist/Album B/1. Title.{flac,mp3}
/// .hidden/secret.flac
/// Artist/notes.txt
/// README
/// ```
fn make_source_tree(src: &Path) {
    write_file(&src.join("Artist/Album A/01 Intro.flac"), "flac-a");
    write_file(&src.join("Artist/Album A/01 Intro.mp3"), "mp3-a");
    write_file(&src.join("Artist/Album A/01 Intro.ogg"), "ogg-a");
    write_file(&src.join("Artist/Album A/02 Outro.mp3"), "mp3-b");
    write_file(&src.join("Artist/Album A/02 Outro.ogg"), "ogg-b");
    write_file(&src.join("Artist/Album B/1. Title.flac"), "flac-c");
    write_file(&src.join("Artist/Album B/1. Title.mp3"), "mp3-c");
    write_file(&src.join(".hidden/secret.flac"), "flac-h");
    write_file(&src.join("Artist/notes.txt"), "txt");
    write_file(&src.join("README"), "readme");
}

/// Independent expected-state builder (deliberately reimplemented with
/// plain string handling, not the musman library).
///
/// Returns the desired output files as relative path -> source path, for
/// the formats tree and the max-qual tree. `exclude` are the output
/// roots: when they are nested inside the source tree they exist (and
/// are full of links) by the time this runs, so they must be pruned from
/// the walk just like the binary does.
fn expected_state(
    src: &Path,
    order: &[&str],
    exclude: &[PathBuf],
) -> (BTreeMap<String, PathBuf>, BTreeMap<String, PathBuf>) {
    let mut format_links: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut best: BTreeMap<String, (usize, String, PathBuf)> = BTreeMap::new();

    let mut stack = vec![src.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if exclude
            .iter()
            .any(|ex| dir == *ex || dir.starts_with(ex.as_path()))
        {
            continue;
        }
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let file_type = entry.file_type().unwrap();
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(dot) = name.rfind('.') else {
                continue;
            };
            if dot == 0 || dot + 1 == name.len() {
                continue;
            }
            let ext = &name[dot + 1..];
            let Some(index) = order.iter().position(|f| *f == ext) else {
                continue;
            };
            let rel = path.strip_prefix(src).unwrap();
            let rel_str = rel.to_string_lossy().into_owned();
            format_links.insert(format!("{ext}/{rel_str}"), path.clone());

            let stem = &name[..dot];
            let dir_str = rel
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let key = if dir_str.is_empty() {
                stem.to_string()
            } else {
                format!("{dir_str}/{stem}")
            };
            match best.get_mut(&key) {
                Some(current) if current.0 <= index => {}
                Some(current) => *current = (index, ext.to_string(), path.clone()),
                None => {
                    best.insert(key, (index, ext.to_string(), path.clone()));
                }
            }
        }
    }

    let mut track_links = BTreeMap::new();
    for (key, (_, ext, path)) in best {
        track_links.insert(format!("{key}.{ext}"), path);
    }
    (format_links, track_links)
}

/// Assert that `out_root` contains exactly the expected files and that
/// each one is a hard link of the recorded source file.
fn assert_tree_matches(out_root: &Path, expected: &BTreeMap<String, PathBuf>) {
    let actual = list_files(out_root);
    let actual_rels: BTreeSet<String> = actual.keys().cloned().collect();
    let expected_rels: BTreeSet<String> = expected.keys().cloned().collect();
    assert_eq!(
        actual_rels,
        expected_rels,
        "file set mismatch in {}",
        out_root.display()
    );
    for (rel, src_path) in expected {
        let actual_path = actual.get(rel).unwrap();
        assert_eq!(
            inode(actual_path),
            inode(src_path),
            "{rel} is not a hard link of its source"
        );
    }
}

/// Assert the directory structure matches the files exactly: no missing
/// and no superfluous (e.g. stale empty) directories.
fn assert_dirs_match(out_root: &Path, expected_files: &BTreeMap<String, PathBuf>) {
    let expected = expected_dirs(expected_files);
    let actual = list_dirs(out_root);
    assert_eq!(
        actual,
        expected,
        "directory structure mismatch in {}",
        out_root.display()
    );
}

/// Expected destination file set (relative path -> source path) for a sync:
/// `only` = `Some(ext)` yields that format's files at their source-relative
/// paths; `None` yields one file per track named `<track>.<best ext>`.
fn sync_expected(src: &Path, exclude: &[PathBuf], only: Option<&str>) -> BTreeMap<String, PathBuf> {
    let (format_links, track_links) = expected_state(src, FORMATS, exclude);
    let mut out = BTreeMap::new();
    match only {
        Some(ext) => {
            let prefix = format!("{ext}/");
            for (rel, path) in format_links {
                if let Some(stripped) = rel.strip_prefix(&prefix) {
                    out.insert(stripped.to_string(), path);
                }
            }
        }
        None => out.extend(track_links),
    }
    out
}

/// Assert `target` holds exactly the expected files, each an independent
/// copy (same content, different inode) of its source, with matching dirs.
fn assert_sync_matches(target: &Path, expected: &BTreeMap<String, PathBuf>) {
    let actual = list_files(target);
    let actual_rels: BTreeSet<String> = actual.keys().cloned().collect();
    let expected_rels: BTreeSet<String> = expected.keys().cloned().collect();
    assert_eq!(
        actual_rels,
        expected_rels,
        "file set mismatch in {}",
        target.display()
    );
    for (rel, src_path) in expected {
        let actual_path = actual.get(rel).unwrap();
        assert_eq!(
            fs::read(actual_path).unwrap(),
            fs::read(src_path).unwrap(),
            "{rel} content differs from its source"
        );
        assert_ne!(
            inode(actual_path),
            inode(src_path),
            "{rel} must be an independent copy, not a hard link"
        );
    }
    assert_dirs_match(target, expected);
}

/// Run `musman link` on the given roots with all managed formats.
fn run_musman(src: &Path, formats: &Path, max_qual: &Path, extra: &[&str]) -> (String, String) {
    let mut args: Vec<String> = vec!["link".into()];
    extend_common(&mut args, src, formats, max_qual, extra);
    let args: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run_ok(&args)
}

/// Append the flags shared by `link` and `sync` (`-s/-i/-m/-f...`).
fn extend_common(
    args: &mut Vec<String>,
    src: &Path,
    formats: &Path,
    max_qual: &Path,
    extra: &[&str],
) {
    args.extend([
        "-s".into(),
        src.display().to_string(),
        "-i".into(),
        formats.display().to_string(),
        "-m".into(),
        max_qual.display().to_string(),
        "--no-config".into(),
        "--yes".into(),
    ]);
    for format in FORMATS {
        args.push("-f".into());
        args.push((*format).into());
    }
    args.extend(extra.iter().map(|s| s.to_string()));
}

/// Run `musman sync` on the given source into `target` with all managed
/// formats and the given `--only`/`--best` selection.
fn run_sync(
    src: &Path,
    target: &Path,
    formats: &Path,
    max_qual: &Path,
    selection: &[&str],
    extra: &[&str],
) -> (String, String) {
    let mut args: Vec<String> = vec!["sync".into(), "-t".into(), target.display().to_string()];
    extend_common(&mut args, src, formats, max_qual, selection);
    args.extend(extra.iter().map(|s| s.to_string()));
    let args: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run_ok(&args)
}

// ---------------------------------------------------------------------
// Layout and reconciliation
// ---------------------------------------------------------------------

#[test]
fn fresh_run_creates_full_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    run_musman(&src, &formats, &max_qual, &[]);

    let (expected_formats, expected_tracks) =
        expected_state(&src, FORMATS, &[formats.clone(), max_qual.clone()]);
    assert_tree_matches(&formats, &expected_formats);
    assert_tree_matches(&max_qual, &expected_tracks);
    assert_dirs_match(&formats, &expected_formats);
    assert_dirs_match(&max_qual, &expected_tracks);
    assert!(
        !max_qual.join(".stfolder").exists(),
        "musman must not create a .stfolder"
    );
    let expected_rels: Vec<&str> = expected_formats.keys().map(|s| s.as_str()).collect();
    assert!(expected_rels.contains(&"flac/Artist/Album A/01 Intro.flac"));
    assert!(expected_rels.contains(&"flac/.hidden/secret.flac"));
    assert!(expected_rels.contains(&"mp3/Artist/Album A/02 Outro.mp3"));
    assert!(
        !expected_rels
            .iter()
            .any(|k| k.starts_with("ogg/Artist/Album B"))
    );
    assert!(!expected_rels.iter().any(|k| k.contains("notes")));
}

#[test]
fn second_run_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    run_musman(&src, &formats, &max_qual, &[]);
    let before = snapshot(&formats);

    let (out, _) = run_musman(&src, &formats, &max_qual, &[]);
    assert!(out.contains("0 created"), "expected no creations: {out}");
    assert!(
        out.contains("0 replaced"),
        "expected no replacements: {out}"
    );
    assert!(!out.contains("removed"), "expected no removals: {out}");

    assert_eq!(before, snapshot(&formats), "formats tree changed on re-run");
}

#[test]
fn removing_best_format_falls_back_in_one_run() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write_file(&src.join("Artist/Album/01 Song.flac"), "flac");
    write_file(&src.join("Artist/Album/01 Song.mp3"), "mp3");
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    run_musman(&src, &formats, &max_qual, &[]);
    assert_eq!(
        inode(&max_qual.join("Artist/Album/01 Song.flac")),
        inode(&src.join("Artist/Album/01 Song.flac"))
    );

    fs::remove_file(src.join("Artist/Album/01 Song.flac")).unwrap();
    let (out, _) = run_musman(&src, &formats, &max_qual, &[]);
    assert!(out.contains("files removed"), "expected a removal: {out}");

    assert!(!max_qual.join("Artist/Album/01 Song.flac").exists());
    assert_eq!(
        inode(&max_qual.join("Artist/Album/01 Song.mp3")),
        inode(&src.join("Artist/Album/01 Song.mp3")),
        "max_qual must fall back to the next best format"
    );
    let (expected_formats, expected_tracks) =
        expected_state(&src, FORMATS, &[formats.clone(), max_qual.clone()]);
    assert_tree_matches(&formats, &expected_formats);
    assert_tree_matches(&max_qual, &expected_tracks);
}

#[test]
fn adding_a_better_format_repoints_max_qual() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write_file(&src.join("Artist/Album/01 Song.mp3"), "mp3");
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    run_musman(&src, &formats, &max_qual, &[]);
    assert_eq!(
        inode(&max_qual.join("Artist/Album/01 Song.mp3")),
        inode(&src.join("Artist/Album/01 Song.mp3"))
    );

    write_file(&src.join("Artist/Album/01 Song.flac"), "flac");
    run_musman(&src, &formats, &max_qual, &[]);

    assert_eq!(
        inode(&max_qual.join("Artist/Album/01 Song.flac")),
        inode(&src.join("Artist/Album/01 Song.flac"))
    );
    assert!(
        !max_qual.join("Artist/Album/01 Song.mp3").exists(),
        "the worse max-qual link must be removed"
    );
}

#[test]
fn replacing_a_source_file_repoints_its_links() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let target = src.join("Artist/Album/01 Song.flac");
    write_file(&target, "old");
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    run_musman(&src, &formats, &max_qual, &[]);
    let old_ino = inode(&target);
    assert_eq!(
        inode(&formats.join("flac/Artist/Album/01 Song.flac")),
        old_ino
    );
    assert_eq!(inode(&max_qual.join("Artist/Album/01 Song.flac")), old_ino);

    let new_file = src.join("Artist/Album/new.tmp");
    write_file(&new_file, "new contents");
    fs::rename(&new_file, &target).unwrap();
    let new_ino = inode(&target);
    assert_ne!(old_ino, new_ino);

    let (out, _) = run_musman(&src, &formats, &max_qual, &[]);
    assert!(
        out.contains("2 replaced") || out.contains("1 replaced"),
        "expected replacements: {out}"
    );
    assert_eq!(
        inode(&formats.join("flac/Artist/Album/01 Song.flac")),
        new_ino,
        "formats link must follow the new source file"
    );
    assert_eq!(
        inode(&max_qual.join("Artist/Album/01 Song.flac")),
        new_ino,
        "max-qual link must follow the new source file"
    );
}

#[test]
fn unmanaged_format_subtrees_are_cleaned() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    write_file(&formats.join("wav/Artist/old.wav"), "wav");
    write_file(&formats.join("mp3/Artist/stray.txt"), "txt");
    fs::create_dir_all(formats.join("mp3/empty/")).unwrap();

    let (out, _) = run_musman(&src, &formats, &max_qual, &[]);
    assert!(
        out.contains("files removed"),
        "junk files must be removed: {out}"
    );

    let (expected_formats, expected_tracks) =
        expected_state(&src, FORMATS, &[formats.clone(), max_qual.clone()]);
    assert_tree_matches(&formats, &expected_formats);
    assert_tree_matches(&max_qual, &expected_tracks);
    assert_dirs_match(&formats, &expected_formats);
    assert!(!formats.join("wav").exists());
    assert!(!formats.join("mp3/empty").exists());
}

#[test]
fn deleting_source_files_removes_their_links_and_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write_file(&src.join("Artist/Album/01 Song.ogg"), "ogg");
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    run_musman(&src, &formats, &max_qual, &[]);
    assert!(formats.join("ogg/Artist/Album/01 Song.ogg").is_file());
    assert!(max_qual.join("Artist/Album/01 Song.ogg").is_file());

    fs::remove_file(src.join("Artist/Album/01 Song.ogg")).unwrap();
    let (out, _) = run_musman(&src, &formats, &max_qual, &[]);
    assert!(
        out.contains("files removed: 2"),
        "both links must go: {out}"
    );

    assert!(
        !formats.join("ogg").exists(),
        "the whole empty format subtree must be pruned"
    );
    assert!(
        !max_qual.join("Artist/Album").exists(),
        "the empty album directory must be pruned"
    );
}

// ---------------------------------------------------------------------
// Real-world shape: sparse, deep trees
// ---------------------------------------------------------------------

#[test]
fn sparse_tree_with_single_song_albums() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");

    let mut song_count = 0usize;
    for artist in 0..30 {
        for album in 0..4 {
            let base = format!("Artist {artist:02}/Album {album:02}/01 Song");
            write_file(&src.join(format!("{base}.flac")), "flac");
            if (artist + album) % 3 == 0 {
                write_file(&src.join(format!("{base}.mp3")), "mp3");
            }
            song_count += 1;
        }
    }
    assert_eq!(song_count, 120);

    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let (out, _) = run_musman(&src, &formats, &max_qual, &[]);
    assert!(out.contains("120 tracks"), "expected 120 tracks: {out}");

    let (expected_formats, expected_tracks) =
        expected_state(&src, FORMATS, &[formats.clone(), max_qual.clone()]);
    assert_tree_matches(&formats, &expected_formats);
    assert_tree_matches(&max_qual, &expected_tracks);
    assert_dirs_match(&formats, &expected_formats);
    assert_dirs_match(&max_qual, &expected_tracks);

    let (out, _) = run_musman(&src, &formats, &max_qual, &[]);
    assert!(out.contains("0 created"), "re-run must be a no-op: {out}");
    assert_dirs_match(&formats, &expected_formats);
}

#[test]
fn dense_and_sparse_albums_coexist() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");

    write_file(&src.join("Soloist/Only/01 Song.flac"), "flac");
    let mut n = 0;
    for song in 0..15 {
        let base = format!("Band/Greatest Hits/{song:02} Song");
        write_file(&src.join(format!("{base}.flac")), "flac");
        write_file(&src.join(format!("{base}.mp3")), "mp3");
        n += 1;
    }
    assert_eq!(n, 15);

    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    run_musman(&src, &formats, &max_qual, &[]);

    let (expected_formats, expected_tracks) =
        expected_state(&src, FORMATS, &[formats.clone(), max_qual.clone()]);
    assert_tree_matches(&formats, &expected_formats);
    assert_tree_matches(&max_qual, &expected_tracks);
    assert_dirs_match(&formats, &expected_formats);
    assert_eq!(expected_formats.len(), 1 + 30);
    assert_eq!(expected_tracks.len(), 16);
}

#[test]
fn filenames_with_spaces_quotes_and_dots() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let base = "My Artist/Best \"Album\" 2024/01 Greatest Hit (Remastered) 9. Edit";
    write_file(&src.join(format!("{base}.flac")), "flac");
    write_file(&src.join(format!("{base}.mp3")), "mp3");
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    run_musman(&src, &formats, &max_qual, &[]);

    let (expected_formats, expected_tracks) =
        expected_state(&src, FORMATS, &[formats.clone(), max_qual.clone()]);
    assert_tree_matches(&formats, &expected_formats);
    assert_tree_matches(&max_qual, &expected_tracks);
    assert!(formats.join(format!("flac/{base}.flac")).is_file());
    assert!(max_qual.join(format!("{base}.flac")).is_file());
}

// ---------------------------------------------------------------------
// Safety
// ---------------------------------------------------------------------

#[test]
fn source_tree_is_never_modified() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    write_file(&formats.join("wav/junk.wav"), "junk");
    write_file(&max_qual.join("stale.flac"), "stale");

    let before = snapshot(&src);
    run_musman(&src, &formats, &max_qual, &[]);
    let after = snapshot(&src);

    assert_eq!(before, after, "the source tree was modified");
}

#[test]
fn nested_output_inside_source_is_safe() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write_file(&src.join("Artist/Album/01 Song.flac"), "flac");
    write_file(&src.join("Artist/Album/01 Song.mp3"), "mp3");

    let formats = src.join("formats");
    let max_qual = src.join("max_qual");
    run_musman(&src, &formats, &max_qual, &[]);

    let (expected_formats, expected_tracks) =
        expected_state(&src, FORMATS, &[formats.clone(), max_qual.clone()]);
    assert_tree_matches(&formats, &expected_formats);
    assert_tree_matches(&max_qual, &expected_tracks);
    assert!(
        !formats.join("flac/formats").exists() && !max_qual.join("formats").exists(),
        "the output trees must not link themselves"
    );

    let (out, _) = run_musman(&src, &formats, &max_qual, &[]);
    assert!(out.contains("0 created"), "re-run must be a no-op: {out}");
    assert_tree_matches(&formats, &expected_formats);
    assert_tree_matches(&max_qual, &expected_tracks);
}

#[test]
fn layout_refusals_are_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = root.join("src");
    fs::create_dir_all(source.join("sub")).unwrap();

    let (code, _, err) = run(&[
        "link",
        "-s",
        &source.display().to_string(),
        "-i",
        &source.display().to_string(),
        "-f",
        "flac",
    ]);
    assert_eq!(code, 2, "source == formats root must be refused");
    assert!(err.contains("same as an output directory"), "{err}");

    let (code, _, _err) = run(&[
        "link",
        "-s",
        &source.display().to_string(),
        "-m",
        &source.display().to_string(),
        "-f",
        "flac",
    ]);
    assert_eq!(code, 2, "source == max-qual root must be refused");

    let sub = source.join("sub");
    let (code, _, err) = run(&[
        "link",
        "-s",
        &sub.display().to_string(),
        "-i",
        &source.display().to_string(),
        "-f",
        "flac",
    ]);
    assert_eq!(code, 2, "source inside an output root must be refused");
    assert!(err.contains("inside an output directory"), "{err}");

    let (code, _, err) = run(&[
        "link",
        "-s",
        &source.display().to_string(),
        "-i",
        &source.join("out").display().to_string(),
        "-m",
        &source.join("out/max_qual").display().to_string(),
        "-f",
        "flac",
    ]);
    assert_eq!(code, 2, "nested output roots must be refused");
    assert!(err.contains("nested"), "{err}");

    let (code, _, err) = run(&[
        "link",
        "-s",
        &source.display().to_string(),
        "-i",
        &source.join("out").display().to_string(),
        "-m",
        &source.join("out").display().to_string(),
        "-f",
        "flac",
    ]);
    assert_eq!(code, 2, "identical output roots must be refused");
    assert!(err.contains("must differ"), "{err}");
}

#[test]
fn duplicate_format_flags_are_deduped() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write_file(&src.join("Artist/Album/01 Song.flac"), "flac");
    write_file(&src.join("Artist/Album/01 Song.mp3"), "mp3");
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    let args: Vec<String> = vec![
        "link".into(),
        "-s".into(),
        src.display().to_string(),
        "-i".into(),
        formats.display().to_string(),
        "-m".into(),
        max_qual.display().to_string(),
        "-f".into(),
        "flac".into(),
        "-f".into(),
        "mp3".into(),
        "-f".into(),
        "flac".into(),
        "--no-config".into(),
        "--yes".into(),
    ];
    let args: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (out, _) = run_ok(&args);
    assert!(out.contains("2 managed"), "{out}");
    let (expected_formats, expected_tracks) =
        expected_state(&src, &["flac", "mp3"], &[formats.clone(), max_qual.clone()]);
    assert_tree_matches(&formats, &expected_formats);
    assert_tree_matches(&max_qual, &expected_tracks);
}

// ---------------------------------------------------------------------
// syncthing markers and dry run
// ---------------------------------------------------------------------

#[test]
fn stfolder_is_never_created_and_never_touched() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write_file(&src.join("Artist/Album/01 Song.flac"), "flac");
    write_file(&src.join("Artist/Album/01 Song.mp3"), "mp3");
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    // A fresh run must not create a .stfolder.
    run_musman(&src, &formats, &max_qual, &[]);
    assert!(
        !max_qual.join(".stfolder").exists(),
        "musman must not create a .stfolder"
    );

    // A .stfolder that syncthing created itself is left untouched.
    let marker = max_qual.join(".stfolder");
    fs::create_dir_all(&marker).unwrap();
    fs::write(marker.join("conflict.txt"), "syncthing data").unwrap();
    let marker_meta_before = fs::metadata(&marker).unwrap();

    fs::remove_file(src.join("Artist/Album/01 Song.flac")).unwrap();
    run_musman(&src, &formats, &max_qual, &[]);

    let marker_meta_after = fs::metadata(&marker).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        marker_meta_before.ino(),
        marker_meta_after.ino(),
        ".stfolder must not be recreated"
    );
    assert_eq!(
        marker_meta_before.modified().unwrap(),
        marker_meta_after.modified().unwrap(),
        ".stfolder mtime must not churn"
    );
    assert_eq!(
        fs::read_to_string(marker.join("conflict.txt")).unwrap(),
        "syncthing data",
        ".stfolder contents must be untouched"
    );
}

#[test]
fn dry_run_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write_file(&src.join("Artist/Album/01 Song.flac"), "flac");
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    let (out, _) = run_musman(&src, &formats, &max_qual, &["--dry-run", "-v"]);
    assert!(
        out.lines().any(|l| l.starts_with("would create")),
        "dry run must plan creations: {out}"
    );
    assert!(
        !formats.exists(),
        "dry run must not create the formats root"
    );
    assert!(
        !max_qual.exists(),
        "dry run must not create the max-qual root"
    );

    run_musman(&src, &formats, &max_qual, &[]);
    write_file(&src.join("Artist/Album/02 Song.mp3"), "mp3");
    fs::remove_file(src.join("Artist/Album/01 Song.flac")).unwrap();
    write_file(&max_qual.join("Artist/stale.flac"), "stale");

    let before = (snapshot(&formats), snapshot(&max_qual));
    let (out, _) = run_musman(&src, &formats, &max_qual, &["--dry-run", "-v"]);
    assert!(
        out.lines().any(|l| l.starts_with("would create")),
        "dry run must plan the new link: {out}"
    );
    assert!(
        out.lines().any(|l| l.starts_with("would remove")),
        "dry run must plan the stale removal: {out}"
    );
    assert_eq!(
        before,
        (snapshot(&formats), snapshot(&max_qual)),
        "dry run must not touch the disk"
    );
}

// ---------------------------------------------------------------------
// CLI behavior
// ---------------------------------------------------------------------

#[test]
fn usage_errors_exit_with_code_2() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();

    let (code, _, _) = run(&["link", "-s", &src.display().to_string()]);
    assert_eq!(code, 2, "missing -f must be a usage error");

    let (code, _, _) = run(&["link", "--definitely-not-a-flag"]);
    assert_eq!(code, 2, "unknown flags must be a usage error");

    let (code, _, _) = run(&[]);
    assert_eq!(code, 2, "a subcommand is required");

    let (code, _, _) = run(&["definitely-not-a-subcommand"]);
    assert_eq!(code, 2, "unknown subcommands must be a usage error");
}

// ---------------------------------------------------------------------
// Randomized property test
// ---------------------------------------------------------------------

/// Generate a realistic library: `artist/album/song.ext` with albums of
/// one to fifteen songs (usually fewer) and one to three formats per
/// song, plus occasional unmanaged files.
fn generate_library(rng: &mut SmallRng, root: &Path) {
    let artist_pool = ["Artist A", "B C", "X Y Z", "Quoted \"Band\""];
    for i in 0..rng.random_range(2..=6) {
        let artist = &artist_pool[rng.random_range(0..artist_pool.len())];
        let artist_dir = root.join(format!("{artist} {i}"));
        for j in 0..rng.random_range(1..=5) {
            let album_dir = artist_dir.join(format!("Album {j}"));
            let songs = if rng.random_bool(0.4) {
                1
            } else {
                rng.random_range(1..=15)
            };
            for s in 0..songs {
                let stem = format!("{}/{s:02} Song", album_dir.display());
                let mut exts: Vec<&str> = Vec::new();
                if rng.random_bool(0.7) {
                    exts.push("flac");
                }
                if rng.random_bool(0.8) {
                    exts.push("mp3");
                }
                if rng.random_bool(0.4) {
                    exts.push("ogg");
                }
                if exts.is_empty() {
                    exts.push("mp3");
                }
                for ext in exts {
                    write_file(
                        &Path::new(&stem).with_extension(ext),
                        &format!("data-{ext}"),
                    );
                }
                if rng.random_bool(0.1) {
                    write_file(&Path::new(&stem).with_extension("txt"), "notes");
                }
            }
        }
    }
}

#[test]
fn randomized_property_test() {
    let mut rng = SmallRng::seed_from_u64(0x5EED_2026);
    for generation in 0..6 {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let formats = tmp.path().join("formats");
        let max_qual = tmp.path().join("max_qual");
        generate_library(&mut rng, &src);

        let source_before = snapshot(&src);
        run_musman(&src, &formats, &max_qual, &[]);
        assert_eq!(
            snapshot(&src),
            source_before,
            "source modified (gen {generation})"
        );

        let (expected_formats, expected_tracks) =
            expected_state(&src, FORMATS, &[formats.clone(), max_qual.clone()]);
        assert_tree_matches(&formats, &expected_formats);
        assert_tree_matches(&max_qual, &expected_tracks);
        assert_dirs_match(&formats, &expected_formats);

        // Mutation round: drop about a tenth of the source files and add
        // a brand-new artist, then reconcile again.
        let all_files: Vec<PathBuf> = list_files(&src).values().cloned().collect();
        let mut order: Vec<usize> = (0..all_files.len()).collect();
        order.shuffle(&mut rng);
        for i in order.iter().take(all_files.len() / 10 + 1) {
            fs::remove_file(&all_files[*i]).unwrap();
        }
        let new_artist = format!("Mutated {generation}");
        write_file(
            &src.join(format!("{new_artist}/Solo/01 Song.flac")),
            "new flac",
        );
        write_file(
            &src.join(format!("{new_artist}/Solo/01 Song.mp3")),
            "new mp3",
        );

        run_musman(&src, &formats, &max_qual, &[]);
        let (expected_formats, expected_tracks) =
            expected_state(&src, FORMATS, &[formats.clone(), max_qual.clone()]);
        assert_tree_matches(&formats, &expected_formats);
        assert_tree_matches(&max_qual, &expected_tracks);
        assert_dirs_match(&formats, &expected_formats);
    }
}

// ---------------------------------------------------------------------
// Differential test against the legacy script
// ---------------------------------------------------------------------

#[test]
fn matches_legacy_script_on_fresh_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let legacy_src = tmp.path().join("legacy");
    let musman_src = tmp.path().join("musman");
    make_source_tree(&legacy_src);
    make_source_tree(&musman_src);

    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("legacy/create_music_links.sh");
    let out = Command::new("bash")
        .arg(&script)
        .args([
            "-f",
            "flac",
            "-f",
            "mp3",
            "-f",
            "ogg",
            "-s",
            legacy_src.display().to_string().as_str(),
            "-m",
            legacy_src.join("max_qual").display().to_string().as_str(),
            "-i",
            legacy_src.join("formats").display().to_string().as_str(),
        ])
        .output()
        .expect("run legacy script");
    assert!(
        out.status.success(),
        "legacy script failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    run_musman(
        &musman_src,
        &musman_src.join("formats"),
        &musman_src.join("max_qual"),
        &[],
    );

    let legacy_formats = list_files(&legacy_src.join("formats"));
    let musman_formats = list_files(&musman_src.join("formats"));
    let legacy_rels: BTreeSet<_> = legacy_formats.keys().cloned().collect();
    let musman_rels: BTreeSet<_> = musman_formats.keys().cloned().collect();
    assert_eq!(legacy_rels, musman_rels, "formats trees differ");

    let legacy_tracks = list_files(&legacy_src.join("max_qual"));
    let musman_tracks = list_files(&musman_src.join("max_qual"));
    let legacy_track_rels: BTreeSet<_> = legacy_tracks.keys().cloned().collect();
    let musman_track_rels: BTreeSet<_> = musman_tracks.keys().cloned().collect();
    assert_eq!(
        legacy_track_rels, musman_track_rels,
        "max-qual trees differ"
    );

    let (expected_formats, expected_tracks) = expected_state(
        &musman_src,
        FORMATS,
        &[musman_src.join("formats"), musman_src.join("max_qual")],
    );
    assert_tree_matches(&musman_src.join("formats"), &expected_formats);
    assert_tree_matches(&musman_src.join("max_qual"), &expected_tracks);
}

// ---------------------------------------------------------------------
// Performance smoke test
// ---------------------------------------------------------------------

#[test]
fn performance_on_realistic_library() {
    const ARTISTS: usize = 150;
    const ALBUMS: usize = 10;
    const SONGS: usize = 10;

    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    for a in 0..ARTISTS {
        for b in 0..ALBUMS {
            for s in 0..SONGS {
                let base = format!("Artist {a:03}/Album {b:02}/{s:02} Song");
                write_file(&src.join(format!("{base}.flac")), "flac");
                write_file(&src.join(format!("{base}.mp3")), "mp3");
                if a % 3 == 0 {
                    write_file(&src.join(format!("{base}.ogg")), "ogg");
                }
            }
        }
    }

    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let started = Instant::now();
    let (out, _) = run_musman(&src, &formats, &max_qual, &[]);
    let elapsed = started.elapsed();

    let songs = ARTISTS * ALBUMS * SONGS;
    let flac_mp3 = songs * 2;
    let ogg = (ARTISTS / 3) * ALBUMS * SONGS;
    let managed = flac_mp3 + ogg;
    let links = managed + songs;
    println!("musman linked {links} files ({songs} songs) in {elapsed:?}");
    assert!(out.contains(&format!("{managed} managed")), "{out}");
    assert!(out.contains(&format!("{songs} tracks")), "{out}");
    assert!(out.contains(&format!("{links} created")), "{out}");
    assert!(
        elapsed < Duration::from_secs(120),
        "smoke bound violated: {elapsed:?}"
    );

    let (out, _) = run_musman(&src, &formats, &max_qual, &[]);
    assert!(out.contains("0 created"), "re-run must be a no-op: {out}");

    let (expected_formats, expected_tracks) =
        expected_state(&src, FORMATS, &[formats.clone(), max_qual.clone()]);
    assert_eq!(expected_formats.len(), managed);
    assert_eq!(expected_tracks.len(), songs);
    assert_tree_matches(&formats, &expected_formats);
    assert_tree_matches(&max_qual, &expected_tracks);
}

// ---------------------------------------------------------------------
// sync subcommand
// ---------------------------------------------------------------------

/// Set up a sync sandbox: a source tree plus separate link roots and target.
struct SyncSandbox {
    /// Held only so the temporary directory outlives the test.
    #[allow(dead_code)]
    tmp: tempfile::TempDir,
    src: PathBuf,
    formats: PathBuf,
    max_qual: PathBuf,
    target: PathBuf,
}

fn make_sync_sandbox() -> SyncSandbox {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let target = tmp.path().join("target");
    SyncSandbox {
        tmp,
        src,
        formats,
        max_qual,
        target,
    }
}

impl SyncSandbox {
    fn sync(&self, selection: &[&str], extra: &[&str]) -> (String, String) {
        run_sync(
            &self.src,
            &self.target,
            &self.formats,
            &self.max_qual,
            selection,
            extra,
        )
    }

    fn exclude(&self) -> Vec<PathBuf> {
        vec![self.formats.clone(), self.max_qual.clone()]
    }
}

#[test]
fn sync_only_copies_selected_format() {
    let sb = make_sync_sandbox();
    sb.sync(&["--only", "flac"], &[]);

    let expected = sync_expected(&sb.src, &sb.exclude(), Some("flac"));
    assert_eq!(expected.len(), 3, "three flac files expected: {expected:?}");
    assert_sync_matches(&sb.target, &expected);
}

#[test]
fn sync_best_copies_one_file_per_track() {
    let sb = make_sync_sandbox();
    sb.sync(&["--best"], &[]);

    let expected = sync_expected(&sb.src, &sb.exclude(), None);
    // 01 Intro (flac), 02 Outro (mp3, no flac), 1. Title (flac), secret (flac).
    assert_eq!(expected.len(), 4, "four tracks expected: {expected:?}");
    assert!(expected.contains_key("Artist/Album A/01 Intro.flac"));
    assert!(expected.contains_key("Artist/Album A/02 Outro.mp3"));
    assert_sync_matches(&sb.target, &expected);
}

#[test]
fn sync_jobs_one_copies_correctly() {
    let sb = make_sync_sandbox();
    sb.sync(&["--only", "flac"], &["--jobs", "1"]);

    let expected = sync_expected(&sb.src, &sb.exclude(), Some("flac"));
    assert_sync_matches(&sb.target, &expected);
}

#[test]
fn sync_flush_copies_correctly() {
    let sb = make_sync_sandbox();
    sb.sync(&["--best"], &["--flush"]);

    let expected = sync_expected(&sb.src, &sb.exclude(), None);
    assert_sync_matches(&sb.target, &expected);
}

#[test]
fn sync_jobs_zero_is_a_usage_error() {
    let sb = make_sync_sandbox();
    let mut args: Vec<String> = vec!["sync".into(), "-t".into(), sb.target.display().to_string()];
    extend_common(
        &mut args,
        &sb.src,
        &sb.formats,
        &sb.max_qual,
        &["--only", "flac"],
    );
    args.extend(["--jobs".into(), "0".into()]);
    let args: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

    let (code, _out, err) = run(&args);
    assert_eq!(code, 2, "--jobs 0 must be a usage error: {err}");
    assert!(
        err.contains("--jobs"),
        "the error must name the flag: {err}"
    );
}

#[test]
fn sync_progress_is_hidden_without_a_tty() {
    let sb = make_sync_sandbox();
    // stderr is a pipe here, so the progress display must stay hidden:
    // no escape sequences, no carriage returns, no phase labels.
    let (_, err) = sb.sync(&["--best"], &["--no-progress"]);

    assert!(
        !err.contains('\u{1b}'),
        "escape sequence leaked to stderr: {err:?}"
    );
    assert!(
        !err.contains('\r'),
        "carriage return leaked to stderr: {err:?}"
    );
    for label in ["scanning", "linking", "copying", "removing"] {
        assert!(
            !err.contains(label),
            "phase label {label:?} leaked to stderr: {err:?}"
        );
    }
}

#[test]
fn sync_second_run_is_idempotent() {
    let sb = make_sync_sandbox();
    sb.sync(&["--only", "flac"], &[]);
    let before = snapshot(&sb.target);

    let (out, _) = sb.sync(&["--only", "flac"], &[]);
    assert!(out.contains("0 copied"), "re-run must copy nothing: {out}");

    assert_eq!(
        before,
        snapshot(&sb.target),
        "an up-to-date target must not be rewritten"
    );
}

#[test]
fn sync_updates_only_changed_files() {
    let sb = make_sync_sandbox();
    sb.sync(&["--only", "flac"], &[]);
    let before = snapshot(&sb.target);

    // Change one source file's content (and thus its size).
    let changed = "Artist/Album A/01 Intro.flac";
    write_file(&sb.src.join(changed), "flac-a, re-encoded and longer");
    let (out, _) = sb.sync(&["--only", "flac"], &[]);

    let after = snapshot(&sb.target);
    assert!(
        out.contains("1 copied"),
        "exactly one file re-copied: {out}"
    );
    assert_ne!(
        before[changed].0, after[changed].0,
        "the changed file must be re-copied"
    );
    assert_eq!(
        after[changed].1,
        b"flac-a, re-encoded and longer".to_vec(),
        "content must be updated"
    );
    for rel in before.keys() {
        if rel != changed {
            assert_eq!(
                before[rel].0, after[rel].0,
                "{rel} was not changed and must keep its inode"
            );
        }
    }
}

#[test]
fn sync_removes_stale_files_and_prunes_directories() {
    let sb = make_sync_sandbox();
    sb.sync(&["--only", "flac"], &[]);
    assert!(sb.target.join(".hidden/secret.flac").is_file());

    fs::remove_file(sb.src.join(".hidden/secret.flac")).unwrap();
    let (out, _) = sb.sync(&["--only", "flac"], &[]);
    assert!(
        out.contains("files removed"),
        "the stale file must go: {out}"
    );

    assert!(!sb.target.join(".hidden/secret.flac").exists());
    assert!(
        !sb.target.join(".hidden").exists(),
        "the now-empty directory must be pruned"
    );
    let expected = sync_expected(&sb.src, &sb.exclude(), Some("flac"));
    assert_sync_matches(&sb.target, &expected);
}

#[test]
fn sync_no_delete_keeps_stale_files() {
    let sb = make_sync_sandbox();
    sb.sync(&["--only", "flac"], &[]);
    assert!(sb.target.join(".hidden/secret.flac").is_file());

    fs::remove_file(sb.src.join(".hidden/secret.flac")).unwrap();
    sb.sync(&["--only", "flac"], &["--no-delete"]);

    assert!(
        sb.target.join(".hidden/secret.flac").is_file(),
        "--no-delete must keep files the view no longer contains"
    );
}

#[test]
fn sync_preserves_source_mtime() {
    use std::fs::{File, FileTimes};
    use std::time::SystemTime;

    let sb = make_sync_sandbox();
    let file = sb.src.join("Artist/Album A/01 Intro.flac");
    let pinned = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    File::open(&file)
        .unwrap()
        .set_times(FileTimes::new().set_modified(pinned))
        .unwrap();

    sb.sync(&["--only", "flac"], &[]);

    let dest_mtime = fs::metadata(sb.target.join("Artist/Album A/01 Intro.flac"))
        .unwrap()
        .modified()
        .unwrap();
    let diff = dest_mtime
        .duration_since(pinned)
        .or_else(|_| pinned.duration_since(dest_mtime))
        .unwrap();
    assert!(
        diff <= Duration::from_secs(5),
        "dest mtime must track the source mtime (off by {diff:?})"
    );
}

#[test]
fn no_delete_removes_stale_temp_files_keeps_other_data() {
    let sb = make_sync_sandbox();
    sb.sync(&["--only", "flac"], &["--no-delete"]);

    // Simulate the litter a crashed run leaves behind, next to data that is
    // not part of the desired state but which --no-delete must keep.
    let tmp_file = sb.target.join("Artist/Album A/01 Intro.flac.musman-tmp");
    write_file(&tmp_file, "partial copy");
    let other = sb.target.join("Artist/Album A/notes.txt");
    write_file(&other, "user data");

    let (out, stderr) = sb.sync(&["--only", "flac"], &["--no-delete", "-v"]);
    assert!(
        !tmp_file.exists(),
        "stale temp file should be removed: {out} {stderr}"
    );
    assert!(
        other.exists(),
        "unrelated data must survive --no-delete: {out} {stderr}"
    );
    assert!(out.contains("remove"), "removal should be reported: {out}");
    assert!(sb.target.join("Artist/Album A/01 Intro.flac").is_file());
}

#[test]
fn sync_dry_run_writes_nothing() {
    let sb = make_sync_sandbox();

    let (out, _) = sb.sync(&["--only", "flac"], &["--dry-run", "-v"]);
    assert!(
        out.lines().any(|l| l.starts_with("would copy")),
        "dry run must plan the copies: {out}"
    );
    assert!(!sb.target.exists(), "dry run must not create the target");
}

#[test]
fn sync_dry_run_with_flush_writes_nothing() {
    let sb = make_sync_sandbox();

    // A dry run never creates the target, so the flush must be skipped
    // rather than failing on the missing directory.
    let (out, _) = sb.sync(&["--only", "flac"], &["--dry-run", "--flush", "-v"]);
    assert!(
        out.lines().any(|l| l.starts_with("would copy")),
        "dry run must plan the copies: {out}"
    );
    assert!(!sb.target.exists(), "dry run must not create the target");
}

#[test]
fn sync_target_layout_is_checked() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write_file(&src.join("Artist/Album/01 Song.flac"), "flac");
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    // Target == source.
    let (code, _, err) = run(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-t",
        &src.display().to_string(),
        "-f",
        "flac",
        "--only",
        "flac",
    ]);
    assert_eq!(code, 2, "target == source must be refused");
    assert!(err.contains("same as the sync target"), "{err}");

    // Target inside source.
    let (code, _, err) = run(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-t",
        &src.join("device").display().to_string(),
        "-f",
        "flac",
        "--only",
        "flac",
    ]);
    assert_eq!(code, 2, "target inside source must be refused");
    assert!(err.contains("inside the source"), "{err}");

    // Source inside target: the source lives under the target directory.
    let outer = tmp.path().join("outer");
    let inner = outer.join("src");
    write_file(&inner.join("Artist/Album/01 Song.flac"), "flac");
    let (code, _, err) = run(&[
        "sync",
        "-s",
        &inner.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-t",
        &outer.display().to_string(),
        "-f",
        "flac",
        "--only",
        "flac",
    ]);
    assert_eq!(code, 2, "source inside target must be refused");
    assert!(err.contains("inside the sync target"), "{err}");

    // Target == a link output directory.
    let (code, _, err) = run(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-t",
        &formats.display().to_string(),
        "-f",
        "flac",
        "--only",
        "flac",
    ]);
    assert_eq!(code, 2, "target == link output must be refused");
    assert!(err.contains("same as a link output directory"), "{err}");

    // Target inside a link output directory.
    let (code, _, err) = run(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-t",
        &formats.join("device").display().to_string(),
        "-f",
        "flac",
        "--only",
        "flac",
    ]);
    assert_eq!(code, 2, "target inside link output must be refused");
    assert!(err.contains("inside a link output directory"), "{err}");

    // A link output directory inside the target (source stays outside).
    let outside_src = tmp.path().join("outside_src");
    write_file(&outside_src.join("Artist/Album/01 Song.flac"), "flac");
    let container = tmp.path().join("container");
    let inner_link = container.join("formats");
    let other_max_qual = tmp.path().join("other_max_qual");
    let (code, _, err) = run(&[
        "sync",
        "-s",
        &outside_src.display().to_string(),
        "-i",
        &inner_link.display().to_string(),
        "-m",
        &other_max_qual.display().to_string(),
        "-t",
        &container.display().to_string(),
        "-f",
        "flac",
        "--only",
        "flac",
    ]);
    assert_eq!(code, 2, "link output inside target must be refused");
    assert!(err.contains("a link output directory"), "{err}");
    assert!(err.contains("inside the sync target"), "{err}");
}

#[test]
fn sync_only_must_name_a_managed_format() {
    let sb = make_sync_sandbox();
    let (code, _, err) = run(&[
        "sync",
        "-s",
        &sb.src.display().to_string(),
        "-i",
        &sb.formats.display().to_string(),
        "-m",
        &sb.max_qual.display().to_string(),
        "-t",
        &sb.target.display().to_string(),
        "-f",
        "flac",
        "--only",
        "wav",
    ]);
    assert_eq!(code, 2, "--only of an unmanaged format must be refused");
    assert!(err.contains("not one of the managed formats"), "{err}");
}

#[test]
fn sync_selection_is_exactly_one() {
    let sb = make_sync_sandbox();

    // Neither --only nor --best.
    let (code, _, err) = run(&[
        "sync",
        "-s",
        &sb.src.display().to_string(),
        "-i",
        &sb.formats.display().to_string(),
        "-m",
        &sb.max_qual.display().to_string(),
        "-t",
        &sb.target.display().to_string(),
        "-f",
        "flac",
    ]);
    assert_eq!(code, 2, "a selection is required: {err}");

    // Both --only and --best.
    let (code, _, err) = run(&[
        "sync",
        "-s",
        &sb.src.display().to_string(),
        "-i",
        &sb.formats.display().to_string(),
        "-m",
        &sb.max_qual.display().to_string(),
        "-t",
        &sb.target.display().to_string(),
        "-f",
        "flac",
        "--only",
        "flac",
        "--best",
    ]);
    assert_eq!(code, 2, "--only and --best are mutually exclusive: {err}");
}

#[test]
fn sync_source_tree_is_never_modified() {
    let sb = make_sync_sandbox();
    let before = snapshot(&sb.src);
    sb.sync(&["--only", "flac"], &[]);
    sb.sync(&["--best"], &[]);
    assert_eq!(snapshot(&sb.src), before, "the source tree was modified");
}

/// A library that already contains the derived `link` trees (the
/// documented state after a `link` run) must not have them copied into
/// the target when no `-i`/`-m` is given: the default exclusion roots
/// are anchored at the source, not at the CWD.
#[test]
fn sync_does_not_copy_derived_trees_from_the_source() {
    let sb = make_sync_sandbox();
    // Build the derived trees inside the source, as `musman link` would.
    let (format_links, track_links) = expected_state(&sb.src, FORMATS, &[]);
    for (rel, src_path) in &format_links {
        let dest = sb.src.join("formats").join(rel);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(src_path, &dest).unwrap();
    }
    for (rel, src_path) in &track_links {
        let dest = sb.src.join("max_qual").join(rel);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(src_path, &dest).unwrap();
    }

    // Sync without -i/-m: the defaults must exclude the in-source trees.
    let args: Vec<String> = vec![
        "sync".into(),
        "-s".into(),
        sb.src.display().to_string(),
        "-t".into(),
        sb.target.display().to_string(),
        "-f".into(),
        "flac".into(),
        "-f".into(),
        "mp3".into(),
        "-f".into(),
        "ogg".into(),
        "--best".into(),
        "--no-config".into(),
        "--yes".into(),
    ];
    let args: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run_ok(&args);

    let expected = sync_expected(
        &sb.src,
        &[sb.src.join("formats"), sb.src.join("max_qual")],
        None,
    );
    assert_eq!(expected.len(), 4, "four tracks expected: {expected:?}");
    assert!(
        expected
            .values()
            .all(|p| !p.starts_with(sb.src.join("formats"))),
        "derived trees must not be selected: {expected:?}"
    );
    assert_sync_matches(&sb.target, &expected);
}

/// When the exclusion roots point outside the source but the source still
/// contains a tree with a matching name, musman warns (and still runs).
#[test]
fn sync_warns_when_an_in_source_tree_is_not_excluded() {
    let sb = make_sync_sandbox();
    write_file(&sb.src.join("formats/flac/x.flac"), "f");

    let (code, _out, err) = run(&[
        "sync",
        "-s",
        &sb.src.display().to_string(),
        "-i",
        &sb.formats.display().to_string(),
        "-m",
        &sb.max_qual.display().to_string(),
        "-t",
        &sb.target.display().to_string(),
        "-f",
        "flac",
        "--only",
        "flac",
        "--no-config",
        "--yes",
    ]);
    assert_eq!(code, 0, "the warning must not fail the run: {err}");
    assert!(
        err.contains("is inside the source but not excluded by -i/-m"),
        "{err}"
    );
}

// ---------------------------------------------------------------------
// config files and prompts
// ---------------------------------------------------------------------

fn link_config_path(src: &Path) -> PathBuf {
    src.join(".musman.toml")
}

fn sync_config_path(target: &Path) -> PathBuf {
    target.join(".musman.toml")
}

fn read_saved_link(src: &Path) -> musman::SavedLink {
    let content = fs::read_to_string(link_config_path(src)).unwrap();
    toml::from_str(&content).unwrap()
}

fn read_saved_sync(target: &Path) -> musman::SavedSync {
    let content = fs::read_to_string(sync_config_path(target)).unwrap();
    toml::from_str(&content).unwrap()
}

/// Like `assert_sync_matches`, but expects the sync config file itself at
/// the target root.
fn assert_sync_matches_with_config(target: &Path, expected: &BTreeMap<String, PathBuf>) {
    let actual = list_files(target);
    let actual_rels: BTreeSet<String> = actual.keys().cloned().collect();
    let expected_rels: BTreeSet<String> = expected
        .keys()
        .cloned()
        .chain(std::iter::once(".musman.toml".to_string()))
        .collect();
    assert_eq!(
        actual_rels,
        expected_rels,
        "file set mismatch in {}",
        target.display()
    );
    for (rel, src_path) in expected {
        let actual_path = actual.get(rel).unwrap();
        assert_eq!(
            fs::read(actual_path).unwrap(),
            fs::read(src_path).unwrap(),
            "{rel} content differs from its source"
        );
        assert_ne!(
            inode(actual_path),
            inode(src_path),
            "{rel} must be an independent copy, not a hard link"
        );
    }
    assert_dirs_match(target, expected);
}

#[test]
fn link_first_run_writes_relative_link_config() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "-f",
        "ogg",
    ]);

    let saved = read_saved_link(&src);
    assert_eq!(
        saved.formats,
        vec!["flac".to_string(), "mp3".to_string(), "ogg".to_string()]
    );
    assert_eq!(saved.formats_root, "../formats");
    assert_eq!(saved.max_qual_root, "../max_qual");

    let (expected_formats, expected_tracks) =
        expected_state(&src, FORMATS, &[formats.clone(), max_qual.clone()]);
    assert_tree_matches(&formats, &expected_formats);
    assert_tree_matches(&max_qual, &expected_tracks);
}

#[test]
fn link_bare_rerun_uses_saved_config() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "-f",
        "ogg",
    ]);

    let (out, _) = run_ok(&["link", "-s", &src.display().to_string()]);
    assert!(out.contains("0 created"), "re-run must be a no-op: {out}");
    assert!(out.contains("0 replaced"), "re-run must be a no-op: {out}");

    let saved = read_saved_link(&src);
    assert_eq!(saved.formats.len(), 3);
}

#[test]
fn link_conflicting_cli_settings_with_yes_updates_config() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "-f",
        "ogg",
    ]);

    run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "--yes",
    ]);

    let saved = read_saved_link(&src);
    assert_eq!(saved.formats, vec!["flac".to_string()]);
    assert_eq!(saved.formats_root, "../formats");
    assert_eq!(saved.max_qual_root, "../max_qual");
}

#[test]
fn link_conflicting_cli_settings_without_yes_keeps_config() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");

    run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "-f",
        "ogg",
    ]);

    let (code, _out, err) = run(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
    ]);
    assert_eq!(code, 0, "the run must still happen: {err}");
    assert!(err.contains("assuming no"), "{err}");
    assert!(err.contains("keeping existing link config"), "{err}");

    let saved = read_saved_link(&src);
    assert_eq!(saved.formats.len(), 3);
}

#[test]
fn sync_pure_uses_link_config_and_writes_sync_config() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let target = tmp.path().join("target");

    run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "-f",
        "ogg",
    ]);

    run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-t",
        &target.display().to_string(),
        "--best",
    ]);

    let saved = read_saved_sync(&target);
    assert_eq!(saved.selection, "best");
    assert!(!saved.no_delete);

    let expected = sync_expected(&src, &[formats.clone(), max_qual.clone()], None);
    assert_sync_matches_with_config(&target, &expected);
}

#[test]
fn sync_missing_link_config_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let target = tmp.path().join("target");

    let (code, _out, err) = run(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-t",
        &target.display().to_string(),
        "--best",
    ]);
    assert_eq!(code, 2, "missing link config must be a usage error: {err}");
    assert!(err.contains("no link config"), "{err}");
}

#[test]
fn sync_link_then_sync_first_run_writes_both_configs() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let target = tmp.path().join("target");

    run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-t",
        &target.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "-f",
        "ogg",
        "--best",
        "--yes",
    ]);

    let link_saved = read_saved_link(&src);
    assert_eq!(link_saved.formats.len(), 3);
    assert_eq!(link_saved.formats_root, "../formats");
    assert_eq!(link_saved.max_qual_root, "../max_qual");

    let sync_saved = read_saved_sync(&target);
    assert_eq!(sync_saved.selection, "best");
    assert!(!sync_saved.no_delete);

    let expected = sync_expected(&src, &[formats.clone(), max_qual.clone()], None);
    assert_sync_matches_with_config(&target, &expected);
}

#[test]
fn sync_link_then_sync_without_yes_aborts_at_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let target = tmp.path().join("target");

    let (code, _out, err) = run(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-t",
        &target.display().to_string(),
        "-f",
        "flac",
        "--best",
    ]);
    assert_eq!(code, 2, "the gate must abort without --yes: {err}");
    assert!(err.contains("assuming no"), "{err}");
    assert!(err.contains("aborting"), "{err}");
    assert!(!link_config_path(&src).exists());
    assert!(!sync_config_path(&target).exists());
    assert!(!target.exists());
    assert!(!formats.exists());
}

#[test]
fn sync_link_then_sync_with_yes_updates_conflicting_configs() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let target = tmp.path().join("target");

    run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-t",
        &target.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "-f",
        "ogg",
        "--best",
        "--yes",
    ]);

    fs::remove_dir_all(&target).unwrap();
    run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-t",
        &target.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "--only",
        "mp3",
        "--no-delete",
        "--yes",
    ]);

    let link_saved = read_saved_link(&src);
    assert_eq!(
        link_saved.formats,
        vec!["flac".to_string(), "mp3".to_string()]
    );

    let sync_saved = read_saved_sync(&target);
    assert_eq!(sync_saved.selection, "only:mp3");
    assert!(sync_saved.no_delete);

    let expected = sync_expected(&src, &[formats.clone(), max_qual.clone()], Some("mp3"));
    assert_sync_matches_with_config(&target, &expected);
}

#[test]
fn sync_pure_conflicting_selection_without_yes_keeps_sync_config() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let target = tmp.path().join("target");

    run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "-f",
        "ogg",
    ]);
    run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-t",
        &target.display().to_string(),
        "--best",
    ]);

    let (code, _out, err) = run(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-t",
        &target.display().to_string(),
        "--only",
        "flac",
    ]);
    assert_eq!(code, 0, "the sync must still happen: {err}");
    assert!(err.contains("assuming no"), "{err}");
    assert!(err.contains("keeping existing sync config"), "{err}");

    let saved = read_saved_sync(&target);
    assert_eq!(saved.selection, "best");

    let expected = sync_expected(&src, &[formats.clone(), max_qual.clone()], Some("flac"));
    assert_sync_matches_with_config(&target, &expected);
}

#[test]
fn sync_no_delete_false_overrides_saved_true() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let target = tmp.path().join("target");

    run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "-f",
        "ogg",
    ]);
    run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-t",
        &target.display().to_string(),
        "--best",
        "--no-delete",
    ]);
    assert!(read_saved_sync(&target).no_delete);

    run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-t",
        &target.display().to_string(),
        "--best",
        "--no-delete=false",
        "--yes",
    ]);
    assert!(!read_saved_sync(&target).no_delete);
}

#[test]
fn sync_config_survives_mirror_deletion() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let target = tmp.path().join("target");

    run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "-f",
        "ogg",
    ]);
    run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-t",
        &target.display().to_string(),
        "--best",
    ]);

    let stale = target.join("stale.txt");
    write_file(&stale, "stale");
    run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-t",
        &target.display().to_string(),
        "--best",
    ]);

    assert!(!stale.exists(), "stale file must be removed");
    assert!(
        sync_config_path(&target).exists(),
        "the sync config must survive mirror deletion"
    );
}

#[test]
fn no_config_suppresses_config_files() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let target = tmp.path().join("target");

    run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "--no-config",
    ]);
    assert!(!link_config_path(&src).exists());

    run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-t",
        &target.display().to_string(),
        "-f",
        "flac",
        "--only",
        "flac",
        "--no-config",
        "--yes",
    ]);
    assert!(!link_config_path(&src).exists());
    assert!(!sync_config_path(&target).exists());
}

#[test]
fn dry_run_does_not_write_or_update_configs() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_source_tree(&src);
    let formats = tmp.path().join("formats");
    let max_qual = tmp.path().join("max_qual");
    let target = tmp.path().join("target");

    run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "-f",
        "mp3",
        "-f",
        "ogg",
    ]);
    run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-t",
        &target.display().to_string(),
        "--best",
    ]);

    let link_before = fs::read_to_string(link_config_path(&src)).unwrap();
    let sync_before = fs::read_to_string(sync_config_path(&target)).unwrap();
    let formats_before = snapshot(&formats);
    let target_before = snapshot(&target);

    let (out, _) = run_ok(&[
        "link",
        "-s",
        &src.display().to_string(),
        "-i",
        &formats.display().to_string(),
        "-m",
        &max_qual.display().to_string(),
        "-f",
        "flac",
        "--dry-run",
    ]);
    assert!(
        out.contains("would update link config"),
        "dry run must report the planned config update: {out}"
    );
    assert_eq!(
        fs::read_to_string(link_config_path(&src)).unwrap(),
        link_before
    );
    assert_eq!(snapshot(&formats), formats_before);

    let (out, _) = run_ok(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-t",
        &target.display().to_string(),
        "--only",
        "flac",
        "--dry-run",
    ]);
    assert!(
        out.contains("would update sync config"),
        "dry run must report the planned config update: {out}"
    );
    assert_eq!(
        fs::read_to_string(sync_config_path(&target)).unwrap(),
        sync_before
    );
    assert_eq!(snapshot(&target), target_before);
}

#[test]
fn relative_link_config_works_from_another_mount_point() {
    let tmp = tempfile::tempdir().unwrap();
    let src1 = tmp.path().join("src1");
    let src2 = tmp.path().join("src2");
    write_file(&src1.join("Artist/Album/01 Song.flac"), "flac");

    run_ok(&[
        "link",
        "-s",
        &src1.display().to_string(),
        "-i",
        &src1.join("formats").display().to_string(),
        "-m",
        &src1.join("max_qual").display().to_string(),
        "-f",
        "flac",
    ]);

    let saved = read_saved_link(&src1);
    assert_eq!(saved.formats_root, "formats");
    assert_eq!(saved.max_qual_root, "max_qual");

    write_file(&src2.join("Artist/Album/01 Song.flac"), "flac");
    fs::copy(link_config_path(&src1), link_config_path(&src2)).unwrap();

    run_ok(&["link", "-s", &src2.display().to_string()]);

    let linked = src2.join("formats/flac/Artist/Album/01 Song.flac");
    assert!(linked.is_file());
    assert_eq!(
        inode(&linked),
        inode(&src2.join("Artist/Album/01 Song.flac"))
    );
}

#[test]
fn invalid_saved_sync_selection_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let target = tmp.path().join("target");
    fs::create_dir_all(&target).unwrap();

    fs::write(
        link_config_path(&src),
        "formats = [\"flac\"]\nformats_root = \"formats\"\nmax_qual_root = \"max_qual\"\n",
    )
    .unwrap();
    fs::write(sync_config_path(&target), "selection = \"bogus\"\n").unwrap();

    let (code, _out, err) = run(&[
        "sync",
        "-s",
        &src.display().to_string(),
        "-t",
        &target.display().to_string(),
        "--best",
    ]);
    assert_eq!(code, 1, "an invalid sync config must fail: {err}");
    assert!(err.contains("invalid selection"), "{err}");
}

#[test]
fn malformed_link_config_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(link_config_path(&src), "not toml").unwrap();

    let (code, _out, err) = run(&["link", "-s", &src.display().to_string(), "-f", "flac"]);
    assert_eq!(code, 1, "a malformed link config must fail: {err}");
    assert!(err.contains("parse link config"), "{err}");
}
