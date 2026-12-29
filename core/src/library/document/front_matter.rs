//! Reading and updating the metadata block of a Markdown file without disturbing the rest.

use serde_yaml_ng::{Mapping, Value};

use crate::markdown::{ToMarkdown, WITH_MILESTONES};

pub(super) fn is_opening_fence(line: &str) -> bool {
    line.trim_start_matches('\u{feff}').starts_with("---")
}

pub(super) fn is_closing_fence(line: &str) -> bool {
    let line = line.trim_end_matches(['\r', '\n']).trim_end_matches(' ');
    line == "---" || line == "..."
}

/// Parses the metadata block at the start of `content`. Returns an empty mapping if there is none.
pub(super) fn parse(content: &str) -> Result<Value, serde_yaml_ng::Error> {
    content.to_markdown(WITH_MILESTONES).metadata()
}

/// Whether `parse` found a metadata block, valid or not.
pub(super) fn is_present(metadata: &Result<Value, serde_yaml_ng::Error>) -> bool {
    !matches!(metadata, Ok(Value::Mapping(mapping)) if mapping.is_empty())
}

/// Splits a Markdown file into its metadata block and the text. Blank lines between them are
/// included with the block, which is empty if the file has none.
pub(super) fn split(content: &str) -> (&str, &str) {
    let mut end = 0;
    let mut in_block = false;
    let mut closed = false;
    for line in content.split_inclusive('\n') {
        if closed {
            if !line.trim().is_empty() {
                break;
            }
        } else if in_block {
            closed = is_closing_fence(line);
        } else if is_opening_fence(line) {
            in_block = true;
        } else if !line.trim().is_empty() {
            break;
        }
        end += line.len();
    }
    // The Markdown parser decides whether this is a metadata block
    if closed && is_present(&parse(&content[..end])) {
        content.split_at(end)
    } else {
        let text = content.to_markdown(WITH_MILESTONES).skip_metadata();
        content.split_at(content.len() - text.as_ref().len())
    }
}

/// Sets `fields` in a metadata block, as returned by [`split`], and removes those that are `None`.
/// Fields that have the right value already and everything else are left as they are, including
/// comments and formatting. If there is no block yet, this creates one.
///
/// Returns `None` if the block does not contain a valid mapping.
pub(super) fn update(block: &str, fields: &[(Value, Option<Value>)]) -> Option<String> {
    let parsed = parse(block);
    if !is_present(&parsed) {
        let fields = fields.iter().cloned();
        let new = Mapping::from_iter(fields.filter_map(|(key, value)| Some((key, value?))));
        return if new.is_empty() {
            Some(block.to_string())
        } else {
            Some(format!("---\n{}---\n", to_yaml(&new)?))
        };
    }
    let current = match parsed {
        Ok(Value::Mapping(current)) => current,
        // Only comments
        Ok(Value::Null) => Mapping::new(),
        _ => return None,
    };
    let mut expected = current.clone();
    let mut updated = block.to_string();
    for (key, value) in fields {
        if current.get(key) == value.as_ref() {
            continue;
        }
        let entry = match value {
            Some(value) => {
                expected.insert(key.clone(), value.clone());
                to_yaml(&Mapping::from_iter([(key.clone(), value.clone())]))?
            }
            None => {
                expected.remove(key);
                String::new()
            }
        };
        updated = replace_entry(&updated, key.as_str()?, &entry);
    }

    let actual = parse(&updated);
    if expected.is_empty() && !is_present(&actual) {
        // Nothing is left. Without content, the fences would not count as a metadata block.
        return Some(String::new());
    }
    let is_correct = match actual {
        Ok(Value::Mapping(actual)) => actual == expected,
        Ok(Value::Null) => expected.is_empty(),
        _ => false,
    };

    // Editing by line does not work for all of YAML. If it went wrong, write the block anew. This
    // loses the formatting but not the values.
    if !is_correct {
        updated = format!("---\n{}---\n", to_yaml(&expected)?);
    }
    Some(updated)
}

fn to_yaml(mapping: &Mapping) -> Option<String> {
    serde_yaml_ng::to_string(mapping).ok()
}

/// Replaces the lines of the top-level `key`, or adds `entry` at the end if there is no such key.
fn replace_entry(block: &str, key: &str, entry: &str) -> String {
    let lines: Vec<&str> = block.split_inclusive('\n').collect();
    let open = lines
        .iter()
        .position(|line| is_opening_fence(line))
        .unwrap_or(0);
    let close = (open + 1..lines.len())
        .find(|&i| is_closing_fence(lines[i]))
        .unwrap_or(lines.len());

    let is_key = |line: &str| {
        line.strip_prefix(key)
            .is_some_and(|rest| rest.trim_start().starts_with(':'))
    };
    let start = (open + 1..close)
        .find(|&i| is_key(lines[i]))
        .unwrap_or(close);
    // The value may continue on lines that are indented or are list items. Blank lines and comments
    // only belong to it if it continues after them.
    let mut end = start;
    for (i, line) in lines.iter().enumerate().take(close).skip(start) {
        if i == start || line.starts_with([' ', '\t', '-']) && !line.trim().is_empty() {
            end = i + 1;
        } else if !line.trim().is_empty() && !line.starts_with('#') {
            break;
        }
    }

    let entry = if lines[open].ends_with("\r\n") {
        entry.replace('\n', "\r\n")
    } else {
        entry.to_string()
    };
    [&lines[..start].concat(), &entry, &lines[end..].concat()]
        .map(String::as_str)
        .concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(block: &str, key: &str, value: Option<&str>) -> Option<String> {
        update(block, &[(key.into(), value.map(Value::from))])
    }

    #[test]
    fn split_keeps_blank_lines_with_the_block() {
        // (block, text)
        for (block, text) in [
            ("", "text"),
            ("", "\n\ntext"),
            ("", "---\n\nnot metadata\n\n---\n"),
            ("", "---\nunclosed: true\n"),
            ("---\na: b\n---\n", "text"),
            ("---\na: b\n---", ""),
            ("\n---\na: b\n...\n\n  \n", "    code\n---\n"),
            ("---\r\na: b\r\n---\r\n\r\n", "text\r\n"),
            ("---\na: b: c\n---\n", "text"),
        ] {
            assert_eq!(split(&format!("{block}{text}")), (block, text));
        }
    }

    #[test]
    fn update_changes_only_the_given_field() {
        let block = "---\n# one\na: 1 # x\nkey:\n- old\n\n# two\nkeys: [b]\n---\n\n";
        assert_eq!(
            set(block, "key", Some("new")).unwrap(),
            "---\n# one\na: 1 # x\nkey: new\n\n# two\nkeys: [b]\n---\n\n"
        );
        assert_eq!(
            set(block, "key", None).unwrap(),
            "---\n# one\na: 1 # x\n\n# two\nkeys: [b]\n---\n\n"
        );
        assert_eq!(
            set(block, "c", Some("new")).unwrap(),
            "---\n# one\na: 1 # x\nkey:\n- old\n\n# two\nkeys: [b]\nc: new\n---\n\n"
        );
    }

    #[test]
    fn update_keeps_windows_line_endings() {
        assert_eq!(
            set("---\r\na: b\r\n---\r\n", "a", Some("c")).unwrap(),
            "---\r\na: c\r\n---\r\n"
        );
    }

    #[test]
    fn update_keeps_values_if_formatting_is_unusual() {
        for block in [
            "---\n{a: 1, key: old}\n---\n",
            "---\n\"key\": old\na: 1\n---\n",
        ] {
            let updated = set(block, "key", Some("new")).unwrap();
            let metadata = parse(&updated).unwrap();
            assert_eq!(metadata.get("key").unwrap(), "new", "{updated}");
            assert_eq!(metadata.get("a").unwrap(), 1, "{updated}");
        }
    }

    #[test]
    fn update_creates_missing_block() {
        assert_eq!(set("", "a", Some("b")).unwrap(), "---\na: b\n---\n");
        assert_eq!(set("", "a", None).unwrap(), "");
    }

    #[test]
    fn update_removes_block_if_nothing_is_left() {
        assert_eq!(set("---\na: b\n---\n\n", "a", None).unwrap(), "");
        assert_eq!(
            set("---\n# x\na: b\n---\n", "a", None).unwrap(),
            "---\n# x\n---\n"
        );
    }

    #[test]
    fn update_refuses_broken_metadata() {
        assert_eq!(set("---\na: b: c\n---\n", "a", Some("d")), None);
    }
}
