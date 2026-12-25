use std::io::{self, Write};

use similar::TextDiff;

const CONTEXT: usize = 3;

/// `bytes` as `diff` compares them: UTF-8 without a NUL byte.
pub(crate) fn text(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
}

/// Prints the unified diff that turns `old`, the text of the file at `path`, into `new`.
///
/// Both header lines name `path`: `git apply` patches the file on the `+++` line, and the file to
/// patch is the one that still has the old text.
pub(crate) fn unified(path: &str, old: &str, new: &str, out: &mut impl Write) -> io::Result<()> {
    // `similar` would end a line at a lone CR too, and git ends one at LF alone. So the lines are
    // split and printed here.
    let old: Vec<&str> = old.split_inclusive('\n').collect();
    let new: Vec<&str> = new.split_inclusive('\n').collect();
    let diff = TextDiff::from_slices(&old, &new);
    writeln!(out, "--- {}\n+++ {}", named('a', path), named('b', path))?;
    for hunk in diff.unified_diff().context_radius(CONTEXT).iter_hunks() {
        writeln!(out, "{}", hunk.header())?;
        for change in hunk.iter_changes() {
            write!(out, "{}", change.tag())?;
            out.write_all(change.value().as_bytes())?;
            if !change.value().ends_with('\n') {
                out.write_all(b"\n\\ No newline at end of file\n")?;
            }
        }
    }
    out.flush()
}

/// `path` on a header line; quoted when a tab or a newline in it would end the name early.
fn named(side: char, path: &str) -> String {
    let name = format!("{side}/{path}");
    if name.contains(char::is_control) {
        format!("{name:?}")
    } else {
        name
    }
}
