use crate::error::{Result, ShoreError};
use crate::model::{DiffRow, DiffRowKind, HunkId, ReviewHunk};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PatchFile {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub old_mode: Option<String>,
    pub new_mode: Option<String>,
    pub similarity: Option<u16>,
    pub is_binary: bool,
    pub hunks: Vec<ReviewHunk>,
}

impl PatchFile {
    pub fn key(&self) -> String {
        self.new_path
            .as_ref()
            .or(self.old_path.as_ref())
            .expect("patch file has at least one path")
            .clone()
    }
}

pub(crate) fn parse_patch(patch: &str) -> Result<Vec<PatchFile>> {
    let mut files = Vec::new();
    let mut current_file: Option<PatchFile> = None;
    let mut current_hunk: Option<ReviewHunk> = None;
    let mut old_line = 0;
    let mut new_line = 0;
    // Rows the open hunk's header still promises on each side. Header lines
    // only occur between `diff --git` and a file's first `@@`, so while either
    // count is outstanding every body-shaped line is a hunk row, even when its
    // text looks like a `--- ` / `+++ ` file header (a removed `-- comment` or
    // an added `++ x` source line).
    let mut old_remaining = 0u32;
    let mut new_remaining = 0u32;

    for line in patch.lines() {
        if let Some(hunk) = current_hunk.as_mut()
            && (old_remaining > 0 || new_remaining > 0)
            && let Some(marker @ (b' ' | b'+' | b'-' | b'\\')) = line.as_bytes().first().copied()
        {
            match marker {
                b' ' => {
                    old_remaining = old_remaining.saturating_sub(1);
                    new_remaining = new_remaining.saturating_sub(1);
                }
                b'+' => new_remaining = new_remaining.saturating_sub(1),
                b'-' => old_remaining = old_remaining.saturating_sub(1),
                _ => {}
            }
            push_hunk_row(hunk, line, &mut old_line, &mut new_line);
            continue;
        }

        if line.starts_with("diff --git ") {
            finish_hunk(&mut current_file, &mut current_hunk);
            if let Some(file) = current_file.take() {
                files.push(file);
            }
            current_file = Some(PatchFile {
                old_path: diff_git_path(line, 'a'),
                new_path: diff_git_path(line, 'b'),
                old_mode: None,
                new_mode: None,
                similarity: None,
                is_binary: false,
                hunks: Vec::new(),
            });
            continue;
        }

        if current_file.is_none() {
            continue;
        }

        if let Some(path) = line.strip_prefix("--- ") {
            current_file.as_mut().expect("current file").old_path = parse_patch_path(path);
            continue;
        }
        if let Some(path) = line.strip_prefix("+++ ") {
            current_file.as_mut().expect("current file").new_path = parse_patch_path(path);
            continue;
        }
        if let Some(mode) = line.strip_prefix("old mode ") {
            current_file.as_mut().expect("current file").old_mode = Some(mode.to_owned());
            continue;
        }
        if let Some(mode) = line.strip_prefix("new mode ") {
            current_file.as_mut().expect("current file").new_mode = Some(mode.to_owned());
            continue;
        }
        if let Some(mode) = line.strip_prefix("new file mode ") {
            current_file.as_mut().expect("current file").new_mode = Some(mode.to_owned());
            continue;
        }
        if let Some(mode) = line.strip_prefix("deleted file mode ") {
            current_file.as_mut().expect("current file").old_mode = Some(mode.to_owned());
            continue;
        }
        if let Some(index) = line.strip_prefix("similarity index ") {
            let similarity = index.trim_end_matches('%').parse().map_err(|error| {
                ShoreError::Message(format!("invalid similarity index {index}: {error}"))
            })?;
            current_file.as_mut().expect("current file").similarity = Some(similarity);
            continue;
        }
        if let Some(path) = line.strip_prefix("rename from ") {
            current_file.as_mut().expect("current file").old_path = Some(path.to_owned());
            continue;
        }
        if let Some(path) = line.strip_prefix("rename to ") {
            current_file.as_mut().expect("current file").new_path = Some(path.to_owned());
            continue;
        }
        if line.starts_with("Binary files ") || line == "GIT binary patch" {
            current_file.as_mut().expect("current file").is_binary = true;
            continue;
        }
        if line.starts_with("@@ ") {
            finish_hunk(&mut current_file, &mut current_hunk);
            let file_key = current_file.as_ref().expect("current file").key();
            let range = parse_hunk_header(line)?;
            old_line = range.old_start;
            new_line = range.new_start;
            old_remaining = range.old_lines;
            new_remaining = range.new_lines;
            current_hunk = Some(ReviewHunk {
                id: HunkId::new(format!(
                    "{}:{}:{}",
                    file_key, range.old_start, range.new_start
                )),
                header: line.to_owned(),
                old_start: range.old_start,
                old_lines: range.old_lines,
                new_start: range.new_start,
                new_lines: range.new_lines,
                rows: Vec::new(),
            });
            continue;
        }

        if let Some(hunk) = current_hunk.as_mut() {
            push_hunk_row(hunk, line, &mut old_line, &mut new_line);
        }
    }

    finish_hunk(&mut current_file, &mut current_hunk);
    if let Some(file) = current_file {
        files.push(file);
    }

    Ok(files)
}

/// Append one hunk-body line as a row, advancing the old/new line cursors.
/// `\ No newline at end of file` markers and unrecognized lines add no row.
fn push_hunk_row(hunk: &mut ReviewHunk, line: &str, old_line: &mut u32, new_line: &mut u32) {
    if line.starts_with('\\') {
        return;
    }
    let Some(marker @ (b' ' | b'+' | b'-')) = line.as_bytes().first().copied() else {
        return;
    };
    // The marker is ASCII, so slicing past it stays on a char boundary.
    let text = line[1..].to_owned();
    match marker {
        b' ' => {
            hunk.rows.push(DiffRow {
                kind: DiffRowKind::Context,
                old_line: Some(*old_line),
                new_line: Some(*new_line),
                text,
            });
            *old_line += 1;
            *new_line += 1;
        }
        b'+' => {
            hunk.rows.push(DiffRow {
                kind: DiffRowKind::Added,
                old_line: None,
                new_line: Some(*new_line),
                text,
            });
            *new_line += 1;
        }
        b'-' => {
            hunk.rows.push(DiffRow {
                kind: DiffRowKind::Removed,
                old_line: Some(*old_line),
                new_line: None,
                text,
            });
            *old_line += 1;
        }
        _ => unreachable!("marker matched above"),
    }
}

fn finish_hunk(file: &mut Option<PatchFile>, hunk: &mut Option<ReviewHunk>) {
    if let (Some(file), Some(hunk)) = (file.as_mut(), hunk.take()) {
        file.hunks.push(hunk);
    }
}

fn parse_patch_path(path: &str) -> Option<String> {
    match path {
        "/dev/null" => None,
        path => path
            .strip_prefix("a/")
            .or_else(|| path.strip_prefix("b/"))
            .or(Some(path))
            .map(str::to_owned),
    }
}

fn diff_git_path(line: &str, prefix: char) -> Option<String> {
    match prefix {
        'a' => line
            .strip_prefix("diff --git a/")
            .and_then(|tail| tail.split_once(" b/").map(|(path, _)| path.to_owned())),
        'b' => line.split_once(" b/").map(|(_, path)| path.to_owned()),
        _ => None,
    }
}

#[derive(Debug)]
struct HunkRange {
    old_start: u32,
    old_lines: u32,
    new_start: u32,
    new_lines: u32,
}

fn parse_hunk_header(header: &str) -> Result<HunkRange> {
    let mut parts = header.split_whitespace();
    let _at = parts.next();
    let old = parts
        .next()
        .ok_or_else(|| ShoreError::Message(format!("missing old range in hunk header {header}")))?;
    let new = parts
        .next()
        .ok_or_else(|| ShoreError::Message(format!("missing new range in hunk header {header}")))?;
    let (old_start, old_lines) = parse_range(old, '-')?;
    let (new_start, new_lines) = parse_range(new, '+')?;

    Ok(HunkRange {
        old_start,
        old_lines,
        new_start,
        new_lines,
    })
}

fn parse_range(range: &str, prefix: char) -> Result<(u32, u32)> {
    let range = range
        .strip_prefix(prefix)
        .ok_or_else(|| ShoreError::Message(format!("range {range} missing prefix {prefix}")))?;
    let (start, lines) = match range.split_once(',') {
        Some((start, lines)) => (start, lines),
        None => (range, "1"),
    };
    Ok((
        start.parse().map_err(|error| {
            ShoreError::Message(format!("invalid range start {start}: {error}"))
        })?,
        lines.parse().map_err(|error| {
            ShoreError::Message(format!("invalid range length {lines}: {error}"))
        })?,
    ))
}

#[cfg(test)]
mod tests {
    use super::{PatchFile, parse_patch};
    use crate::model::DiffRowKind;

    /// `(kind, old_line, new_line, text)` for every row of every hunk.
    fn rows(file: &PatchFile) -> Vec<(DiffRowKind, Option<u32>, Option<u32>, String)> {
        file.hunks
            .iter()
            .flat_map(|hunk| hunk.rows.iter())
            .map(|row| {
                (
                    row.kind.clone(),
                    row.old_line,
                    row.new_line,
                    row.text.clone(),
                )
            })
            .collect()
    }

    fn single_file(patch: &str) -> PatchFile {
        let mut files = parse_patch(patch).expect("patch parses");
        assert_eq!(files.len(), 1, "expected exactly one file: {files:?}");
        files.remove(0)
    }

    fn assert_paths(file: &PatchFile, path: &str) {
        assert_eq!(file.old_path.as_deref(), Some(path));
        assert_eq!(file.new_path.as_deref(), Some(path));
    }

    const HEADER: &str = "diff --git a/q.sql b/q.sql\n\
index 1111111111111111111111111111111111111111..2222222222222222222222222222222222222222 100644\n\
--- a/q.sql\n\
+++ b/q.sql\n";

    #[test]
    fn removed_line_starting_with_double_dash_is_a_hunk_row() {
        let patch = format!(
            "{HEADER}@@ -1,4 +1,3 @@\n select 1;\n--- old comment\n select 2;\n select 3;\n"
        );
        let file = single_file(&patch);

        assert_paths(&file, "q.sql");
        assert_eq!(
            rows(&file),
            vec![
                (
                    DiffRowKind::Context,
                    Some(1),
                    Some(1),
                    "select 1;".to_owned()
                ),
                (
                    DiffRowKind::Removed,
                    Some(2),
                    None,
                    "-- old comment".to_owned()
                ),
                (
                    DiffRowKind::Context,
                    Some(3),
                    Some(2),
                    "select 2;".to_owned()
                ),
                (
                    DiffRowKind::Context,
                    Some(4),
                    Some(3),
                    "select 3;".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn added_line_starting_with_double_plus_is_a_hunk_row() {
        let patch = format!("{HEADER}@@ -1,2 +1,3 @@\n select 1;\n+++ odd\n select 2;\n");
        let file = single_file(&patch);

        assert_paths(&file, "q.sql");
        assert_eq!(
            rows(&file),
            vec![
                (
                    DiffRowKind::Context,
                    Some(1),
                    Some(1),
                    "select 1;".to_owned()
                ),
                (DiffRowKind::Added, None, Some(2), "++ odd".to_owned()),
                (
                    DiffRowKind::Context,
                    Some(2),
                    Some(3),
                    "select 2;".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn removed_and_added_header_lookalikes_in_one_hunk_are_rows() {
        let patch = format!(
            "{HEADER}@@ -1,3 +1,3 @@\n select 1;\n--- a/q.sql\n+++ b/other.sql\n select 2;\n"
        );
        let file = single_file(&patch);

        assert_paths(&file, "q.sql");
        assert_eq!(
            rows(&file),
            vec![
                (
                    DiffRowKind::Context,
                    Some(1),
                    Some(1),
                    "select 1;".to_owned()
                ),
                (DiffRowKind::Removed, Some(2), None, "-- a/q.sql".to_owned()),
                (
                    DiffRowKind::Added,
                    None,
                    Some(2),
                    "++ b/other.sql".to_owned()
                ),
                (
                    DiffRowKind::Context,
                    Some(3),
                    Some(3),
                    "select 2;".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn header_lookalikes_in_a_second_hunk_followed_by_another_file() {
        let patch = format!(
            "{HEADER}@@ -1,2 +1,2 @@\n-a\n+b\n c\n\
@@ -10,3 +10,3 @@\n x\n--- old\n+++ new\n y\n\
diff --git a/next.txt b/next.txt\n\
index 3333333333333333333333333333333333333333..4444444444444444444444444444444444444444 100644\n\
--- a/next.txt\n\
+++ b/next.txt\n\
@@ -1 +1 @@\n-one\n\\ No newline at end of file\n+two\n\\ No newline at end of file\n"
        );
        let files = parse_patch(&patch).expect("patch parses");
        assert_eq!(files.len(), 2);
        let file = &files[0];

        assert_paths(file, "q.sql");
        assert_eq!(file.hunks.len(), 2);
        assert_eq!(
            rows(file)[3..],
            [
                (DiffRowKind::Context, Some(10), Some(10), "x".to_owned()),
                (DiffRowKind::Removed, Some(11), None, "-- old".to_owned()),
                (DiffRowKind::Added, None, Some(11), "++ new".to_owned()),
                (DiffRowKind::Context, Some(12), Some(12), "y".to_owned()),
            ]
        );

        assert_paths(&files[1], "next.txt");
        assert_eq!(
            rows(&files[1]),
            vec![
                (DiffRowKind::Removed, Some(1), None, "one".to_owned()),
                (DiffRowKind::Added, None, Some(1), "two".to_owned()),
            ]
        );
    }

    #[test]
    fn deleted_and_added_files_keep_dev_null_sides_and_zero_length_hunks() {
        let patch = "diff --git a/gone.sql b/gone.sql\n\
deleted file mode 100644\n\
index 1111111111111111111111111111111111111111..0000000000000000000000000000000000000000\n\
--- a/gone.sql\n\
+++ /dev/null\n\
@@ -1,2 +0,0 @@\n--- comment\n-select 1;\n\
diff --git a/new.sql b/new.sql\n\
new file mode 100644\n\
index 0000000000000000000000000000000000000000..2222222222222222222222222222222222222222\n\
--- /dev/null\n\
+++ b/new.sql\n\
@@ -0,0 +1,2 @@\n+++ comment\n+select 1;\n";
        let files = parse_patch(patch).expect("patch parses");
        assert_eq!(files.len(), 2);

        assert_eq!(files[0].old_path.as_deref(), Some("gone.sql"));
        assert_eq!(files[0].new_path, None);
        assert_eq!(
            rows(&files[0]),
            vec![
                (DiffRowKind::Removed, Some(1), None, "-- comment".to_owned()),
                (DiffRowKind::Removed, Some(2), None, "select 1;".to_owned()),
            ]
        );

        assert_eq!(files[1].old_path, None);
        assert_eq!(files[1].new_path.as_deref(), Some("new.sql"));
        assert_eq!(
            rows(&files[1]),
            vec![
                (DiffRowKind::Added, None, Some(1), "++ comment".to_owned()),
                (DiffRowKind::Added, None, Some(2), "select 1;".to_owned()),
            ]
        );
    }

    #[test]
    fn rename_binary_and_mode_only_entries_still_parse_headers() {
        let patch = "diff --git a/old.sql b/new.sql\n\
similarity index 90%\n\
rename from old.sql\n\
rename to new.sql\n\
index 1111111111111111111111111111111111111111..2222222222222222222222222222222222222222 100644\n\
--- a/old.sql\n\
+++ b/new.sql\n\
@@ -1,2 +1,2 @@\n keep\n--- was\n+++ now\n\
diff --git a/img.png b/img.png\n\
index 3333333333333333333333333333333333333333..4444444444444444444444444444444444444444 100644\n\
Binary files a/img.png and b/img.png differ\n\
diff --git a/run.sh b/run.sh\n\
old mode 100644\n\
new mode 100755\n";
        let files = parse_patch(patch).expect("patch parses");
        assert_eq!(files.len(), 3);

        assert_eq!(files[0].old_path.as_deref(), Some("old.sql"));
        assert_eq!(files[0].new_path.as_deref(), Some("new.sql"));
        assert_eq!(files[0].similarity, Some(90));
        assert_eq!(
            rows(&files[0]),
            vec![
                (DiffRowKind::Context, Some(1), Some(1), "keep".to_owned()),
                (DiffRowKind::Removed, Some(2), None, "-- was".to_owned()),
                (DiffRowKind::Added, None, Some(2), "++ now".to_owned()),
            ]
        );

        assert_paths(&files[1], "img.png");
        assert!(files[1].is_binary);
        assert!(files[1].hunks.is_empty());

        assert_paths(&files[2], "run.sh");
        assert_eq!(files[2].old_mode.as_deref(), Some("100644"));
        assert_eq!(files[2].new_mode.as_deref(), Some("100755"));
        assert!(files[2].hunks.is_empty());
    }
}
