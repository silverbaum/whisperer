//! keyterms.txt (names and words the transcription model should spell exactly), as the command
//! line and the dashboard edit it.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use crate::config::keyterm_on_line;
use crate::util::write_atomic;

pub const TEMPLATE: &str = "\
# whisperer key terms: names and words the transcription model should spell exactly.
# One per line; lines starting with # are ignored. Examples:
# Kvasir
# Jyrki Väänänen
";

/// How many different terms a keyterms.txt with this text holds.
pub fn count_terms(text: &str) -> usize {
    // The line breaks of Python's `splitlines`, as `Config::load_keyterms` reads the file.
    text.split(['\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}'])
        .filter_map(keyterm_on_line)
        .collect::<HashSet<_>>()
        .len()
}

/// The file's text, or the template while there is no file.
pub fn read_file(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(TEMPLATE.into()),
        read => read,
    }
}

/// Replace the file with `text`, ending in exactly one newline.
pub fn write_file(path: &Path, text: &str) -> io::Result<()> {
    write_atomic(path, format!("{}\n", text.trim_end_matches('\n')).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_distinct_terms() {
        assert_eq!(count_terms(TEMPLATE), 0);
        assert_eq!(count_terms("C#\r\nKvasir # a name\nKvasir\u{2028}Väänänen\n\n#x\n"), 3);
    }

    #[test]
    fn a_missing_file_reads_as_the_template_and_writes_end_in_one_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/keyterms.txt");
        assert_eq!(read_file(&path).unwrap(), TEMPLATE);
        write_file(&path, "Ää\n\n\n").unwrap();
        assert_eq!(read_file(&path).unwrap(), "Ää\n");
        write_file(&path, "").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "\n");
        assert!(read_file(dir.path()).is_err(), "other errors are not the template");
    }
}
