use std::path::Path;

fn levenshtein(a: &str, b: &str) -> usize {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let (la, lb) = (a.len(), b.len());
    if la == 0 {
        return lb;
    }
    if lb == 0 {
        return la;
    }
    let mut prev: Vec<usize> = (0..=lb).collect();
    let mut current = vec![0usize; lb + 1];
    for i in 1..=la {
        current[0] = i;
        for j in 1..=lb {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            current[j] = (prev[j] + 1)
                .min(current[j - 1] + 1)
                .min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut current);
    }
    prev[lb]
}

fn normalize_whitespace(value: &str) -> String {
    let mut out = String::new();
    let mut in_space = false;
    for ch in value.chars() {
        if ch.is_whitespace() {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    out.trim().to_string()
}

fn strip_leading_whitespace(value: &str) -> String {
    value
        .split('\n')
        .map(|line| line.trim_start_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn fuzzy_file_suggestions(abs_dir: &Path, missing_name: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(abs_dir) else {
        return vec![];
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| !kind.is_dir())
                .unwrap_or(false)
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let lower_target = missing_name.to_lowercase();
    let mut candidates: Vec<(usize, String)> = vec![];
    for name in names {
        let lower_name = name.to_lowercase();
        let distance = levenshtein(&lower_name, &lower_target);
        let max_len = name.len().max(missing_name.len());
        if distance <= max_len / 2 {
            candidates.push((distance, name));
        }
    }
    candidates.sort_by_key(|(distance, _)| *distance);
    candidates
        .into_iter()
        .take(3)
        .map(|(_, name)| name)
        .collect()
}

fn try_exact_replace(
    content: &str,
    old_str: &str,
    new_str: &str,
    replace_all: bool,
) -> Result<(String, usize), String> {
    let count = content.matches(old_str).count();
    if count == 0 {
        return Err("oldString not found in content".into());
    }
    if !replace_all && count > 1 {
        return Err(format!(
            "found {count} occurrences of oldString; set replaceAll=true to replace all, or use more context to make oldString unique"
        ));
    }
    let result = if replace_all {
        content.replace(old_str, new_str)
    } else {
        content.replacen(old_str, new_str, 1)
    };
    Ok((result, count))
}

fn try_indent_fuzzy_replace(
    content: &str,
    old_str: &str,
    new_str: &str,
) -> Result<(String, usize), String> {
    let old_normalized = strip_leading_whitespace(old_str);
    let content_lines: Vec<&str> = content.split('\n').collect();
    let old_lines: Vec<&str> = old_str.split('\n').collect();
    if content_lines.len() < old_lines.len() {
        return Err("oldString not found after indentation normalization".into());
    }
    let mut match_start: Option<usize> = None;
    for index in 0..=(content_lines.len() - old_lines.len()) {
        let candidate = content_lines[index..index + old_lines.len()].join("\n");
        if strip_leading_whitespace(&candidate) == old_normalized {
            match_start = Some(index);
            break;
        }
    }
    let Some(match_start) = match_start else {
        return Err("oldString not found after indentation normalization".into());
    };
    let old_part = content_lines[match_start..match_start + old_lines.len()].join("\n");
    Ok((content.replacen(&old_part, new_str, 1), 1))
}

fn try_whitespace_fuzzy_replace(
    content: &str,
    old_str: &str,
    new_str: &str,
) -> Result<(String, usize), String> {
    let old_normalized = normalize_whitespace(old_str);
    let content_lines: Vec<&str> = content.split('\n').collect();
    let old_lines: Vec<&str> = old_str.split('\n').collect();
    if content_lines.len() < old_lines.len() {
        return Err("oldString not found after whitespace normalization".into());
    }
    let mut match_start: Option<usize> = None;
    for index in 0..=(content_lines.len() - old_lines.len()) {
        let candidate = content_lines[index..index + old_lines.len()].join("\n");
        if normalize_whitespace(&candidate) == old_normalized {
            match_start = Some(index);
            break;
        }
    }
    let Some(match_start) = match_start else {
        return Err("oldString not found after whitespace normalization".into());
    };
    let old_part = content_lines[match_start..match_start + old_lines.len()].join("\n");
    Ok((content.replacen(&old_part, new_str, 1), 1))
}

pub(crate) fn apply_string_replace(
    rel_path: &str,
    content: &str,
    old_str: &str,
    new_str: &str,
    replace_all: bool,
) -> Result<(String, usize), String> {
    if old_str.is_empty() {
        return Err("oldString is required".into());
    }
    if old_str == new_str {
        return Err("oldString and newString must be different".into());
    }
    let mut result = try_exact_replace(content, old_str, new_str, replace_all);
    if matches!(&result, Err(error) if error.contains("not found")) {
        result = try_indent_fuzzy_replace(content, old_str, new_str);
    }
    if matches!(&result, Err(error) if error.contains("not found")) {
        result = try_whitespace_fuzzy_replace(content, old_str, new_str);
    }
    match result {
        Ok(value) => Ok(value),
        Err(error) if error.contains("not found") => {
            Err(format_edit_not_found_error(rel_path, content, old_str))
        }
        Err(error) if error.contains("occurrences of oldString") => Err(format!(
            "{error}. Tip: widen oldString with surrounding unique context, or set replaceAll=true"
        )),
        Err(error) => Err(error),
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ClosestMatch {
    start_line: usize,
    end_line: usize,
    snippet: String,
    score: f64,
}

fn split_lines(content: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = content.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

fn find_closest_content_matches(
    content: &str,
    old_str: &str,
    max_candidates: usize,
) -> Vec<ClosestMatch> {
    let max_candidates = if max_candidates == 0 {
        2
    } else {
        max_candidates
    };
    let mut old_lines = split_lines(old_str);
    if old_lines.is_empty() {
        return vec![];
    }
    let content_lines = split_lines(content);
    if content_lines.is_empty() {
        return vec![];
    }
    let mut target_norm = normalize_whitespace(old_str);
    let mut window = old_lines.len();
    if window > 40 {
        window = 40;
        old_lines.truncate(window);
        target_norm = normalize_whitespace(&old_lines.join("\n"));
    }
    let max_scan = content_lines.len().min(4000);
    let mut best: Vec<ClosestMatch> = vec![];
    let consider = |start: usize, size: usize, best: &mut Vec<ClosestMatch>| {
        if size == 0 || start + size > content_lines.len() || start >= max_scan {
            return;
        }
        let snippet = content_lines[start..start + size].join("\n");
        let norm = normalize_whitespace(&snippet);
        if norm.is_empty() && target_norm.is_empty() {
            return;
        }
        let distance = levenshtein(&norm, &target_norm);
        let denom = norm.len().max(target_norm.len());
        if denom == 0 {
            return;
        }
        let score = 1.0 - distance as f64 / denom as f64;
        if score < 0.35 {
            return;
        }
        best.push(ClosestMatch {
            start_line: start + 1,
            end_line: start + size,
            snippet,
            score,
        });
    };
    if content_lines.len() >= window {
        for index in 0..=(content_lines.len() - window) {
            if index >= max_scan {
                break;
            }
            consider(index, window, &mut best);
        }
    }
    if window > 1 && content_lines.len() >= window - 1 {
        for index in 0..=(content_lines.len() - (window - 1)) {
            if index >= max_scan {
                break;
            }
            consider(index, window - 1, &mut best);
        }
    }
    if window < content_lines.len() {
        for index in 0..=(content_lines.len() - (window + 1)) {
            if index >= max_scan {
                break;
            }
            consider(index, window + 1, &mut best);
        }
    }
    best.sort_by(|left, right| {
        if left.score != right.score {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        } else {
            left.start_line.cmp(&right.start_line)
        }
    });
    let mut out: Vec<ClosestMatch> = vec![];
    for candidate in best {
        if out.iter().any(|kept| {
            candidate.start_line <= kept.end_line && candidate.end_line >= kept.start_line
        }) {
            continue;
        }
        out.push(candidate);
        if out.len() >= max_candidates {
            break;
        }
    }
    out
}

fn looks_like_line_number_prefix(value: &str) -> bool {
    let mut prefixed = 0;
    let mut checked = 0;
    for line in value.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        checked += 1;
        let bytes = line.as_bytes();
        let mut index = 0;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index > 0 && index < bytes.len() && (bytes[index] == b':' || bytes[index] == b'|') {
            prefixed += 1;
        }
        if checked >= 3 {
            break;
        }
    }
    checked > 0 && prefixed == checked
}

fn truncate_line(value: &str, max_len: usize) -> String {
    if value.len() <= max_len {
        return value.to_string();
    }
    let mut end = max_len;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... (line truncated to {max_len} chars)", &value[..end])
}

fn format_edit_not_found_error(rel_path: &str, content: &str, old_str: &str) -> String {
    let mut out = format!("oldString not found in {rel_path:?} after exact and fuzzy matching.\n");
    if looks_like_line_number_prefix(old_str) {
        out.push_str(
            "\nHint: oldString looks like it includes read_file line-number prefixes (e.g. \"12: \"). Those are NOT part of the file — strip them and retry.\n",
        );
    }
    let matches = find_closest_content_matches(content, old_str, 2);
    if !matches.is_empty() {
        out.push_str(
            "\nClosest match(es) in the current file — compare carefully and retry with exact text from the file:\n",
        );
        for (index, item) in matches.iter().enumerate() {
            out.push_str(&format!(
                "\n[{}] lines {}-{} (similarity {:.0}%):\n",
                index + 1,
                item.start_line,
                item.end_line,
                item.score * 100.0
            ));
            for (offset, line) in item.snippet.split('\n').enumerate() {
                out.push_str(&format!(
                    "{}| {}\n",
                    item.start_line + offset,
                    truncate_line(line, 200)
                ));
            }
        }
    } else {
        out.push_str(
            "\nNo close match found. Re-read the file with read_file and copy oldString from the current contents.\n",
        );
    }
    out.push_str(
        "\nTips: preserve exact indentation/whitespace; if the file changed, read_file again; for several replacements in one file use edit_batch; for diff hunks use apply_patch.",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_indent_and_whitespace_replacements_match_go() {
        let content = "fn main() {\n    let x = 1;\n}\n";
        let (result, count) =
            apply_string_replace("a.rs", content, "let   x = 1;", "    let x = 2;", false).unwrap();
        assert_eq!(count, 1);
        assert_eq!(result, "fn main() {\n    let x = 2;\n}\n");
        let (result, count) = apply_string_replace(
            "a.rs",
            content,
            "let x = 1;\n   }",
            "    let x = 3;\n}",
            false,
        )
        .unwrap();
        assert_eq!(count, 1);
        assert_eq!(result, "fn main() {\n    let x = 3;\n}\n");
        let error = apply_string_replace("a.rs", content, "missing", "x", false).unwrap_err();
        assert!(error.contains("oldString not found in \"a.rs\""));
    }

    #[test]
    fn not_found_hints_and_closest_matches_are_actionable() {
        let content = "alpha\nbeta gamma\ndelta\n";
        let error = format_edit_not_found_error("note.txt", content, "beta gama");
        assert!(
            error.contains("oldString not found in \"note.txt\" after exact and fuzzy matching.")
        );
        assert!(error.contains("Closest match(es)"));
        assert!(error.contains("Tips: preserve exact indentation"));
        let prefixed = format_edit_not_found_error("note.txt", content, "2: beta gama");
        assert!(prefixed.contains("line-number prefixes"));
        let duplicate = apply_string_replace("a", "aa aa", "aa", "bb", false).unwrap_err();
        assert!(duplicate.contains("2 occurrences of oldString"));
        assert!(duplicate.contains("replaceAll=true"));
    }

    #[test]
    fn fuzzy_file_suggestions_rank_and_limit() {
        let temp = tempfile::tempdir().unwrap();
        for name in [
            "notes.txt",
            "nots.txt",
            "other.md",
            "note.txt",
            "very-long-name.png",
        ] {
            std::fs::write(temp.path().join(name), "x").unwrap();
        }
        let suggestions = fuzzy_file_suggestions(temp.path(), "note.txt");
        assert!(suggestions.len() <= 3);
        assert!(suggestions.iter().any(|name| name == "note.txt"));
        assert!(suggestions
            .iter()
            .any(|name| name == "notes.txt" || name == "nots.txt"));
    }
}
