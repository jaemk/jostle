//! Groups failures by what they say.

use crate::run::Exit;

/// How many of the last lines make a failure's signature.
const SIGNATURE_LINES: usize = 5;

/// What a failure says, without what changes from run to run.
pub fn signature(exit: &Exit, output: &str) -> String {
    let lines: Vec<String> = output
        .lines()
        .map(normalize)
        .filter(|l| !l.is_empty())
        .collect();
    let from = lines.len().saturating_sub(SIGNATURE_LINES);
    format!("{}\n{}", exit.short(), lines[from..].join("\n"))
}

/// One line with its numbers, times, hex numbers, paths of temporary files, and colors
/// taken out.
pub fn normalize(line: &str) -> String {
    let plain = strip_colors(line);
    let mut out = String::with_capacity(plain.len());
    let chars: Vec<char> = plain.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let starts_a_token =
            i == 0 || !(chars[i - 1].is_alphanumeric() || "/._-".contains(chars[i - 1]));
        if c == '/' && starts_a_token && is_temporary(&chars[i..]) {
            while i < chars.len() && !"\"'()[]<>,;: \t`".contains(chars[i]) {
                i += 1;
            }
            out.push_str("<tmp>");
            continue;
        } else if c == '0'
            && matches!(chars.get(i + 1), Some('x' | 'X'))
            && is_hex_at(&chars, i + 2)
        {
            i += 2;
            while i < chars.len() && chars[i].is_ascii_hexdigit() {
                i += 1;
            }
            out.push_str("0x?");
            continue;
        } else if c.is_ascii_alphanumeric() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            out.push_str(&word_without_numbers(&word));
            // A decimal fraction belongs to the number before it.
            if chars.get(i) == Some(&'.')
                && chars.get(i + 1).is_some_and(char::is_ascii_digit)
                && word.chars().all(|c| c.is_ascii_digit())
            {
                i += 1;
                while chars.get(i).is_some_and(char::is_ascii_digit) {
                    i += 1;
                }
            }
            continue;
        } else {
            out.push(c);
        }
        i += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_hex_at(chars: &[char], at: usize) -> bool {
    chars.get(at).is_some_and(|c| c.is_ascii_hexdigit())
}

fn is_temporary(rest: &[char]) -> bool {
    let text: String = rest.iter().take(24).collect();
    [
        "/tmp/",
        "/var/tmp/",
        "/var/folders/",
        "/dev/shm/",
        "/run/user/",
    ]
    .iter()
    .any(|p| text.starts_with(p))
}

/// A word made of letters and digits: all digits is a number, a long run of hex digits with
/// a digit in it is a hash or an address, and digits inside a word are numbers too.
fn word_without_numbers(word: &str) -> String {
    let digits = word.chars().filter(char::is_ascii_digit).count();
    if digits == 0 {
        return word.to_string();
    }
    if digits == word.len() {
        return "N".to_string();
    }
    if word.len() >= 8 && word.chars().all(|c| c.is_ascii_hexdigit()) {
        return "<hex>".to_string();
    }
    let mut out = String::new();
    let mut in_number = false;
    for c in word.chars() {
        if c.is_ascii_digit() {
            if !in_number {
                out.push('N');
            }
            in_number = true;
        } else {
            in_number = false;
            out.push(c);
        }
    }
    out
}

pub fn strip_colors(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('\x40'..='\x7e').contains(&c) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub struct Group {
    pub signature: String,
    pub count: usize,
    /// The first of the failures, by the order that they were given in.
    pub first: usize,
    /// All of them, in the same order.
    pub members: Vec<usize>,
}

/// Failures that say the same, the most frequent group first. Equal groups keep the order
/// that their first failure came in.
pub fn group(failures: &[(&Exit, &str)]) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    for (i, (exit, output)) in failures.iter().enumerate() {
        let signature = signature(exit, output);
        match groups.iter_mut().find(|g| g.signature == signature) {
            Some(g) => {
                g.count += 1;
                g.members.push(i);
            }
            None => groups.push(Group {
                signature,
                count: 1,
                first: i,
                members: vec![i],
            }),
        }
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g.count));
    groups
}

/// The last `n` lines of an output, without colors.
pub fn tail(output: &str, n: usize) -> Vec<String> {
    let lines: Vec<String> = output.lines().map(strip_colors).collect();
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(0, |i| i + 1);
    let from = end.saturating_sub(n);
    lines[from..end].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_times_and_hex_are_taken_out() {
        assert_eq!(normalize("took 1.52s for 300 items"), "took Ns for N items");
        assert_eq!(normalize("at 12:34:56"), "at N:N:N");
        assert_eq!(normalize("ptr 0x7ffd1234abcd freed"), "ptr 0x? freed");
        assert_eq!(
            normalize("commit 3f2a9c81b7e0 failed"),
            "commit <hex> failed"
        );
        assert_eq!(normalize("worker7 died"), "workerN died");
        assert_eq!(
            normalize("test result: FAILED. 1 passed; 1 failed;"),
            "test result: FAILED. N passed; N failed;"
        );
    }

    #[test]
    fn temporary_paths_and_colors_are_taken_out() {
        assert_eq!(
            normalize("cannot open /tmp/.tmpAb12Cd/data.json: No such file"),
            "cannot open <tmp>: No such file"
        );
        assert_eq!(
            normalize("\x1b[31mFAILED\x1b[0m (/var/folders/x1/T/abc) done"),
            "FAILED (<tmp>) done"
        );
        // A path that is not a temporary one stays.
        assert_eq!(normalize("in /home/a/src/lib.rs"), "in /home/a/src/lib.rs");
    }

    #[test]
    fn failures_that_say_the_same_are_one_group() {
        let one = Exit::Code(1);
        let two = Exit::Code(2);
        let out_a = "setup\nassertion failed: left 3 right 4\n";
        let out_b = "setup\nassertion failed: left 9 right 5\n";
        let out_c = "setup\ntimed out after 5.1s\n";
        let groups = group(&[(&one, out_a), (&one, out_c), (&one, out_b), (&two, out_a)]);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].count, 2);
        assert_eq!(groups[0].members, vec![0, 2]);
        // The ties keep the order they came in, and the exit status tells groups apart.
        assert_eq!(groups[1].first, 1);
        assert_eq!(groups[2].first, 3);
    }

    #[test]
    fn only_the_last_lines_count() {
        let one = Exit::Code(1);
        let a = "noise 1\nnoise 2\nnoise 3\na\nb\nc\nd\ne\n";
        let b = "other\na\nb\nc\nd\ne\n";
        assert_eq!(group(&[(&one, a), (&one, b)]).len(), 1);
    }

    #[test]
    fn the_tail_ends_at_the_last_line_with_text() {
        assert_eq!(tail("a\nb\nc\n\n\n", 2), vec!["b", "c"]);
        assert_eq!(tail("", 3), Vec::<String>::new());
    }
}
