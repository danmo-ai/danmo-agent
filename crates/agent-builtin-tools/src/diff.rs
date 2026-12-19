#[derive(Clone, Copy, PartialEq, Eq)]
enum OpKind {
    Equal,
    Delete,
    Insert,
}

struct DiffOp {
    kind: OpKind,
    line: String,
    old_idx: Option<usize>,
    new_idx: Option<usize>,
}

fn split_lines(value: &str) -> Vec<&str> {
    if value.is_empty() {
        return vec![];
    }
    let mut lines: Vec<&str> = value.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

fn myers_diff(a: &[&str], b: &[&str]) -> Vec<DiffOp> {
    let n = a.len();
    let m = b.len();
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else if dp[i + 1][j] >= dp[i][j + 1] {
                dp[i + 1][j]
            } else {
                dp[i][j + 1]
            };
        }
    }
    let mut ops = vec![];
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push(DiffOp {
                kind: OpKind::Equal,
                line: a[i].to_string(),
                old_idx: Some(i),
                new_idx: Some(j),
            });
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(DiffOp {
                kind: OpKind::Delete,
                line: a[i].to_string(),
                old_idx: Some(i),
                new_idx: None,
            });
            i += 1;
        } else {
            ops.push(DiffOp {
                kind: OpKind::Insert,
                line: b[j].to_string(),
                old_idx: None,
                new_idx: Some(j),
            });
            j += 1;
        }
    }
    while i < n {
        ops.push(DiffOp {
            kind: OpKind::Delete,
            line: a[i].to_string(),
            old_idx: Some(i),
            new_idx: None,
        });
        i += 1;
    }
    while j < m {
        ops.push(DiffOp {
            kind: OpKind::Insert,
            line: b[j].to_string(),
            old_idx: None,
            new_idx: Some(j),
        });
        j += 1;
    }
    ops
}

fn write_hunk(out: &mut String, ops: &[DiffOp], start: usize, end: usize) {
    let (mut old_start, mut new_start) = (0usize, 0usize);
    let (mut old_count, mut new_count) = (0usize, 0usize);
    let (mut old_set, mut new_set) = (false, false);
    for op in &ops[start..end] {
        match op.kind {
            OpKind::Equal => {
                if !old_set {
                    if let Some(idx) = op.old_idx {
                        old_start = idx + 1;
                        old_set = true;
                    }
                }
                if !new_set {
                    if let Some(idx) = op.new_idx {
                        new_start = idx + 1;
                        new_set = true;
                    }
                }
                old_count += 1;
                new_count += 1;
            }
            OpKind::Delete => {
                if !old_set {
                    if let Some(idx) = op.old_idx {
                        old_start = idx + 1;
                        old_set = true;
                    }
                }
                old_count += 1;
            }
            OpKind::Insert => {
                if !new_set {
                    if let Some(idx) = op.new_idx {
                        new_start = idx + 1;
                        new_set = true;
                    }
                }
                new_count += 1;
            }
        }
    }
    out.push_str(&format!(
        "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
    ));
    for op in &ops[start..end] {
        match op.kind {
            OpKind::Equal => {
                out.push(' ');
                out.push_str(&op.line);
                out.push('\n');
            }
            OpKind::Delete => {
                out.push('-');
                out.push_str(&op.line);
                out.push('\n');
            }
            OpKind::Insert => {
                out.push('+');
                out.push_str(&op.line);
                out.push('\n');
            }
        }
    }
}

/// Unified diff of two file contents, labelled with `path`.
pub fn unified_diff(path: &str, old_content: &str, new_content: &str) -> String {
    let old_lines = split_lines(old_content);
    let new_lines = split_lines(new_content);
    if old_lines == new_lines {
        return String::new();
    }
    let ops = myers_diff(&old_lines, &new_lines);
    let normalized = path.replace('\\', "/");
    let mut out = String::new();
    out.push_str(&format!("--- a/{normalized}\n"));
    out.push_str(&format!("+++ b/{normalized}\n"));
    const CTX: usize = 3;
    let mut i = 0usize;
    while i < ops.len() {
        while i < ops.len() && ops[i].kind == OpKind::Equal {
            i += 1;
        }
        if i >= ops.len() {
            break;
        }
        let change_start = i;
        let hunk_start = change_start.saturating_sub(CTX);
        let mut j = change_start;
        while j < ops.len() {
            if ops[j].kind != OpKind::Equal {
                j += 1;
                continue;
            }
            let mut eq = 0usize;
            let mut k = j;
            while k < ops.len() && ops[k].kind == OpKind::Equal {
                eq += 1;
                k += 1;
            }
            if k >= ops.len() {
                if eq > CTX {
                    j += CTX;
                } else {
                    j = k;
                }
                break;
            }
            if eq <= 2 * CTX {
                j = k;
                continue;
            }
            j += CTX;
            break;
        }
        let hunk_end = j;
        write_hunk(&mut out, &ops, hunk_start, hunk_end);
        i = hunk_end;
        while i < ops.len() && ops[i].kind == OpKind::Equal {
            i += 1;
        }
    }
    out
}
