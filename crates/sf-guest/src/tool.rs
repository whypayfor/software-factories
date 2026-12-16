//! Turning ACP tool call updates into titles and unified diffs.

use std::path::Path;

use serde_json::Value;
use sf_core::session::{ToolKind, ToolStatus};

const MAX_TOOL_OUTPUT: usize = 64 * 1024;
const CONTEXT_LINES: usize = 3;

const TOOL_NAMES: [&str; 8] = [
    "bash", "shell", "sh", "execute", "exec", "run", "terminal", "cmd",
];

/// Merged state of one ACP tool call across its initial event and updates.
pub(crate) struct ToolCallState {
    /// Enriched title emitted on events for this call.
    pub(crate) title: String,
    /// Most recent title received from the agent.
    raw_title: String,
    /// Whether the emitted title has been fixed.
    title_final: bool,
    /// Agent tool name, when the call reported one.
    tool_name: Option<String>,
    /// Call category.
    pub(crate) kind: ToolKind,
    /// Call progress.
    pub(crate) status: ToolStatus,
    /// Locations reported by the agent, as absolute or relative paths.
    locations: Vec<String>,
    /// Raw input reported by the agent.
    raw_input: Option<Value>,
    /// Output text or unified diff, truncated to 64 KiB.
    pub(crate) output: String,
}

impl Default for ToolCallState {
    fn default() -> Self {
        Self {
            title: String::new(),
            raw_title: String::new(),
            title_final: false,
            tool_name: None,
            kind: ToolKind::Other,
            status: ToolStatus::Pending,
            locations: Vec::new(),
            raw_input: None,
            output: String::new(),
        }
    }
}

impl ToolCallState {
    /// Applies an ACP `tool_call` or `tool_call_update` payload.
    pub(crate) fn apply(&mut self, update: &Value, cwd: &str) {
        if let Some(title) = update.get("title").and_then(Value::as_str) {
            self.raw_title = title.to_string();
        }
        if let Some(name) = update.get("name").and_then(Value::as_str) {
            self.tool_name = Some(name.to_string());
        }
        if let Some(kind) = update.get("kind").and_then(Value::as_str) {
            self.kind = parse_tool_kind(kind);
        }
        if let Some(status) = update.get("status").and_then(Value::as_str) {
            self.status = parse_tool_status(status);
        }
        if let Some(locations) = update.get("locations").and_then(Value::as_array) {
            let parsed: Vec<String> = locations
                .iter()
                .filter_map(|location| location.get("path").and_then(Value::as_str))
                .filter(|path| !path.is_empty())
                .map(ToString::to_string)
                .collect();
            if !parsed.is_empty() {
                self.locations = parsed;
            }
        }
        if let Some(raw_input) = update.get("rawInput") {
            merge_raw_input(&mut self.raw_input, raw_input);
        }
        if !self.title_final {
            let candidate = enrich_title(
                &self.raw_title,
                self.kind,
                self.tool_name.as_deref(),
                &self.locations,
                self.raw_input.as_ref(),
                cwd,
            );
            self.title = candidate;
            if self.title != self.raw_title
                || !is_only_tool_name(&self.raw_title, self.tool_name.as_deref())
            {
                self.title_final = true;
            }
        }
        if let Some(content) = update.get("content").and_then(Value::as_array) {
            let text = match unified_diff_content(content, cwd) {
                Some(diff) => diff,
                None => join_tool_text(content),
            };
            self.output = truncate_output(&text);
        }
    }
}

/// Merges a raw input object into the stored raw input.
fn merge_raw_input(stored: &mut Option<Value>, update: &Value) {
    let Some(update) = update.as_object() else {
        return;
    };
    if update.is_empty() {
        return;
    }
    let target = stored.get_or_insert_with(|| Value::Object(serde_json::Map::new()));
    if let Some(target) = target.as_object_mut() {
        for (key, value) in update {
            target.insert(key.clone(), value.clone());
        }
    } else {
        *stored = Some(Value::Object(update.clone()));
    }
}

/// Builds the title shown for a tool call.
fn enrich_title(
    raw_title: &str,
    kind: ToolKind,
    tool_name: Option<&str>,
    locations: &[String],
    raw_input: Option<&Value>,
    cwd: &str,
) -> String {
    if kind == ToolKind::Execute
        && let Some(command) = raw_command(raw_input)
        && is_only_tool_name(raw_title, tool_name)
    {
        return command.to_string();
    }
    if kind == ToolKind::Execute {
        return raw_title.to_string();
    }

    let shown: Vec<(&str, String)> = locations
        .iter()
        .filter_map(|raw| display_path(raw, cwd).map(|shown| (raw.as_str(), shown)))
        .collect();
    if shown.is_empty() || title_contains_path(raw_title, &shown) {
        return raw_title.to_string();
    }

    let first = &shown[0].1;
    let mut title = if raw_title.is_empty() {
        first.clone()
    } else {
        format!("{raw_title} {first}")
    };
    if shown.len() > 1 {
        title.push_str(&format!(" (+{} more)", shown.len() - 1));
    }
    title
}

/// Returns the command string in a tool call's raw input.
fn raw_command(raw_input: Option<&Value>) -> Option<&str> {
    let object = raw_input?.as_object()?;
    for key in ["command", "cmd"] {
        if let Some(command) = object.get(key).and_then(Value::as_str)
            && !command.is_empty()
        {
            return Some(command);
        }
    }
    None
}

/// Returns whether a title is just the tool's name.
fn is_only_tool_name(title: &str, tool_name: Option<&str>) -> bool {
    let title = title.trim();
    if title.is_empty() {
        return true;
    }
    if tool_name.is_some_and(|name| name.eq_ignore_ascii_case(title)) {
        return true;
    }
    TOOL_NAMES
        .iter()
        .any(|name| name.eq_ignore_ascii_case(title))
}

/// Returns whether a title already names one of the call's paths.
fn title_contains_path(title: &str, shown: &[(&str, String)]) -> bool {
    if title.contains('/') || title.contains('\\') {
        return true;
    }
    for (raw, display) in shown {
        if !display.is_empty() && title.contains(display) {
            return true;
        }
        if !raw.is_empty() && title.contains(raw) {
            return true;
        }
        if let Some(name) = Path::new(raw).file_name().and_then(|name| name.to_str())
            && !name.is_empty()
            && title.contains(name)
        {
            return true;
        }
    }
    false
}

/// Makes a path relative to the working directory when it is inside it.
fn display_path(path: &str, cwd: &str) -> Option<String> {
    let path = Path::new(path);
    if path.as_os_str().is_empty() {
        return None;
    }
    let cwd = Path::new(cwd);
    if !cwd.as_os_str().is_empty()
        && let Ok(relative) = path.strip_prefix(cwd)
    {
        if relative.as_os_str().is_empty() {
            return None;
        }
        return Some(relative.to_string_lossy().replace('\\', "/"));
    }
    Some(path.to_string_lossy().into_owned())
}

/// Returns a path for diff headers, falling back to `.` for the working directory.
fn header_path(path: &str, cwd: &str) -> String {
    display_path(path, cwd).unwrap_or_else(|| ".".to_string())
}

/// Builds a unified diff from the content's diff entries.
fn unified_diff_content(content: &[Value], cwd: &str) -> Option<String> {
    let mut diffs = Vec::new();
    for item in content {
        if item.get("type").and_then(Value::as_str) != Some("diff") {
            continue;
        }
        let path = item.get("path").and_then(Value::as_str).unwrap_or_default();
        let old = item
            .get("oldText")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let new = item
            .get("newText")
            .and_then(Value::as_str)
            .unwrap_or_default();
        diffs.push(unified_diff(path, old, new, cwd));
    }
    if diffs.is_empty() {
        None
    } else {
        Some(diffs.concat())
    }
}

/// Builds a unified diff for one file.
fn unified_diff(path: &str, old: &str, new: &str, cwd: &str) -> String {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let ops = diff_ops(&old_lines, &new_lines);
    let hunks = build_hunks(&ops, &old_lines, &new_lines, CONTEXT_LINES);
    if hunks.is_empty() {
        return String::new();
    }
    let shown = header_path(path, cwd);
    let mut output = format!("--- a/{shown}\n+++ b/{shown}\n");
    for hunk in hunks {
        output.push_str(&hunk);
    }
    output
}

/// A source line with whether it ended in a newline.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Line<'a> {
    text: &'a str,
    newline: bool,
}

/// Splits text into lines, keeping track of a missing final newline.
fn split_lines(text: &str) -> Vec<Line<'_>> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            lines.push(Line {
                text: &text[start..index],
                newline: true,
            });
            start = index + 1;
        }
    }
    if start < text.len() {
        lines.push(Line {
            text: &text[start..],
            newline: false,
        });
    }
    lines
}

/// One line-level edit operation.
enum Op {
    /// Lines that are the same in both files.
    Equal { old: usize },
    /// A line removed from the old file.
    Delete { old: usize },
    /// A line added to the new file.
    Insert { new: usize },
}

/// Computes a line diff with Myers' algorithm.
fn diff_ops(old: &[Line<'_>], new: &[Line<'_>]) -> Vec<Op> {
    let mut ops = Vec::new();
    diff_recursive(old, 0, new, 0, &mut ops);
    ops
}

/// Recursively diffs slices, trimming common ends before bisecting.
fn diff_recursive(
    old: &[Line<'_>],
    old_base: usize,
    new: &[Line<'_>],
    new_base: usize,
    ops: &mut Vec<Op>,
) {
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }
    for index in 0..prefix {
        ops.push(Op::Equal {
            old: old_base + index,
        });
    }
    let old_mid = &old[prefix..old.len() - suffix];
    let new_mid = &new[prefix..new.len() - suffix];
    let old_mid_base = old_base + prefix;
    let new_mid_base = new_base + prefix;
    if old_mid.is_empty() {
        for index in 0..new_mid.len() {
            ops.push(Op::Insert {
                new: new_mid_base + index,
            });
        }
    } else if new_mid.is_empty() {
        for index in 0..old_mid.len() {
            ops.push(Op::Delete {
                old: old_mid_base + index,
            });
        }
    } else {
        let (split_old, split_new) = bisect(old_mid, new_mid);
        if (split_old == 0 && split_new == 0)
            || (split_old == old_mid.len() && split_new == new_mid.len())
        {
            for index in 0..old_mid.len() {
                ops.push(Op::Delete {
                    old: old_mid_base + index,
                });
            }
            for index in 0..new_mid.len() {
                ops.push(Op::Insert {
                    new: new_mid_base + index,
                });
            }
        } else {
            diff_recursive(
                &old_mid[..split_old],
                old_mid_base,
                &new_mid[..split_new],
                new_mid_base,
                ops,
            );
            diff_recursive(
                &old_mid[split_old..],
                old_mid_base + split_old,
                &new_mid[split_new..],
                new_mid_base + split_new,
                ops,
            );
        }
    }
    for index in 0..suffix {
        ops.push(Op::Equal {
            old: old.len() - suffix + index + old_base,
        });
    }
}

/// Finds the middle split point of two line slices.
fn bisect(old: &[Line<'_>], new: &[Line<'_>]) -> (usize, usize) {
    let n = isize::try_from(old.len()).unwrap_or(isize::MAX);
    let m = isize::try_from(new.len()).unwrap_or(isize::MAX);
    let max_d = (n + m + 1) / 2;
    let v_offset = max_d + 1;
    let v_length = usize::try_from(2 * max_d + 3).unwrap_or(usize::MAX);
    let mut v1 = vec![-1isize; v_length];
    let mut v2 = vec![-1isize; v_length];
    v1[(v_offset + 1) as usize] = 0;
    v2[(v_offset + 1) as usize] = 0;
    let delta = n - m;
    let front = delta % 2 != 0;
    let mut k1start = 0isize;
    let mut k1end = 0isize;
    let mut k2start = 0isize;
    let mut k2end = 0isize;
    for d in 0..max_d {
        let mut k1 = -d + k1start;
        while k1 <= d - k1end {
            let k1_offset = v_offset + k1;
            let mut x1 = if k1 == -d
                || (k1 != d && v1[(k1_offset - 1) as usize] < v1[(k1_offset + 1) as usize])
            {
                v1[(k1_offset + 1) as usize]
            } else {
                v1[(k1_offset - 1) as usize] + 1
            };
            let mut y1 = x1 - k1;
            while x1 < n
                && y1 < m
                && old[usize::try_from(x1).unwrap_or(0)] == new[usize::try_from(y1).unwrap_or(0)]
            {
                x1 += 1;
                y1 += 1;
            }
            v1[k1_offset as usize] = x1;
            if x1 > n {
                k1end += 2;
            } else if y1 > m {
                k1start += 2;
            } else if front {
                let k2_offset = v_offset + delta - k1;
                if k2_offset >= 0 && (k2_offset as usize) < v_length && v2[k2_offset as usize] != -1
                {
                    let x2 = n - v2[k2_offset as usize];
                    if x1 >= x2 {
                        return (
                            usize::try_from(x1).unwrap_or(0),
                            usize::try_from(y1).unwrap_or(0),
                        );
                    }
                }
            }
            k1 += 2;
        }
        let mut k2 = -d + k2start;
        while k2 <= d - k2end {
            let k2_offset = v_offset + k2;
            let mut x2 = if k2 == -d
                || (k2 != d && v2[(k2_offset - 1) as usize] < v2[(k2_offset + 1) as usize])
            {
                v2[(k2_offset + 1) as usize]
            } else {
                v2[(k2_offset - 1) as usize] + 1
            };
            let mut y2 = x2 - k2;
            while x2 < n
                && y2 < m
                && old[usize::try_from(n - x2 - 1).unwrap_or(0)]
                    == new[usize::try_from(m - y2 - 1).unwrap_or(0)]
            {
                x2 += 1;
                y2 += 1;
            }
            v2[k2_offset as usize] = x2;
            if x2 > n {
                k2end += 2;
            } else if y2 > m {
                k2start += 2;
            } else if !front {
                let k1_offset = v_offset + delta - k2;
                if k1_offset >= 0 && (k1_offset as usize) < v_length && v1[k1_offset as usize] != -1
                {
                    let x1 = v1[k1_offset as usize];
                    let y1 = v_offset + x1 - k1_offset;
                    let reverse_x2 = n - x2;
                    if x1 >= reverse_x2 {
                        return (
                            usize::try_from(x1).unwrap_or(0),
                            usize::try_from(y1).unwrap_or(0),
                        );
                    }
                }
            }
            k2 += 2;
        }
    }
    (
        usize::try_from(n).unwrap_or(0),
        usize::try_from(m).unwrap_or(0),
    )
}

/// Formats unified diff hunks for a sequence of line operations.
fn build_hunks(
    ops: &[Op],
    old_lines: &[Line<'_>],
    new_lines: &[Line<'_>],
    context: usize,
) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut index = 0;
    while index < ops.len() {
        if matches!(ops[index], Op::Equal { .. }) {
            index += 1;
            continue;
        }
        let start = index;
        while index < ops.len() && !matches!(ops[index], Op::Equal { .. }) {
            index += 1;
        }
        blocks.push((start, index));
    }
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for (start, end) in blocks {
        if let Some(last) = groups.last_mut()
            && start - last.1 <= 2 * context
        {
            last.1 = end;
            continue;
        }
        groups.push((start, end));
    }
    let mut old_before = vec![0usize; ops.len() + 1];
    let mut new_before = vec![0usize; ops.len() + 1];
    for (position, op) in ops.iter().enumerate() {
        old_before[position + 1] =
            old_before[position] + usize::from(!matches!(op, Op::Insert { .. }));
        new_before[position + 1] =
            new_before[position] + usize::from(!matches!(op, Op::Delete { .. }));
    }
    let mut hunks = Vec::new();
    for (start, end) in groups {
        let mut hunk_start = start;
        let mut before = 0;
        while hunk_start > 0 && before < context && matches!(ops[hunk_start - 1], Op::Equal { .. })
        {
            hunk_start -= 1;
            before += 1;
        }
        let mut hunk_end = end;
        let mut after = 0;
        while hunk_end < ops.len() && after < context && matches!(ops[hunk_end], Op::Equal { .. }) {
            hunk_end += 1;
            after += 1;
        }
        let old_count = old_before[hunk_end] - old_before[hunk_start];
        let new_count = new_before[hunk_end] - new_before[hunk_start];
        let old_start = if old_count == 0 {
            old_before[hunk_start]
        } else {
            old_before[hunk_start] + 1
        };
        let new_start = if new_count == 0 {
            new_before[hunk_start]
        } else {
            new_before[hunk_start] + 1
        };
        let mut hunk = format!(
            "@@ -{} +{} @@\n",
            hunk_range(old_start, old_count),
            hunk_range(new_start, new_count)
        );
        for op in &ops[hunk_start..hunk_end] {
            match *op {
                Op::Equal { old, .. } => write_line(&mut hunk, ' ', old_lines[old]),
                Op::Delete { old } => write_line(&mut hunk, '-', old_lines[old]),
                Op::Insert { new } => write_line(&mut hunk, '+', new_lines[new]),
            }
        }
        hunks.push(hunk);
    }
    hunks
}

/// Formats a hunk range, omitting a count of one.
fn hunk_range(start: usize, count: usize) -> String {
    if count == 1 {
        start.to_string()
    } else {
        format!("{start},{count}")
    }
}

/// Appends one diff line with its prefix and newline marker.
fn write_line(output: &mut String, prefix: char, line: Line<'_>) {
    output.push(prefix);
    output.push_str(line.text);
    output.push('\n');
    if !line.newline {
        output.push_str("\\ No newline at end of file\n");
    }
}

/// Joins the text parts of a tool call's content.
fn join_tool_text(content: &[Value]) -> String {
    let mut parts = Vec::new();
    for item in content {
        match item.get("type").and_then(Value::as_str) {
            Some("content") => {
                if let Some(text) = text_content(item.get("content")) {
                    parts.push(text);
                }
            }
            Some("text") => {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    parts.push(text.to_string());
                }
            }
            _ => {}
        }
    }
    parts.join("\n")
}

/// Returns the text of a content block when it is a text block.
fn text_content(value: Option<&Value>) -> Option<String> {
    let content = value?;
    if content.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    content
        .get("text")
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

/// Truncates tool output to the 64 KiB event limit.
fn truncate_output(text: &str) -> String {
    if text.len() <= MAX_TOOL_OUTPUT {
        return text.to_string();
    }
    let mut end = MAX_TOOL_OUTPUT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Parses an ACP tool kind.
fn parse_tool_kind(kind: &str) -> ToolKind {
    match kind {
        "read" => ToolKind::Read,
        "edit" => ToolKind::Edit,
        "delete" => ToolKind::Delete,
        "move" => ToolKind::Move,
        "search" => ToolKind::Search,
        "execute" => ToolKind::Execute,
        "think" => ToolKind::Think,
        "fetch" => ToolKind::Fetch,
        _ => ToolKind::Other,
    }
}

/// Parses an ACP tool status.
fn parse_tool_status(status: &str) -> ToolStatus {
    match status {
        "pending" => ToolStatus::Pending,
        "in_progress" => ToolStatus::InProgress,
        "completed" => ToolStatus::Completed,
        "failed" => ToolStatus::Failed,
        _ => ToolStatus::Pending,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn apply_all(updates: &[Value], cwd: &str) -> Vec<(String, ToolKind, ToolStatus, String)> {
        let mut state = ToolCallState::default();
        let mut snapshots = Vec::new();
        for update in updates {
            state.apply(update, cwd);
            snapshots.push((
                state.title.clone(),
                state.kind,
                state.status,
                state.output.clone(),
            ));
        }
        snapshots
    }

    fn diff_entry(path: &str, old: Option<&str>, new: &str) -> Value {
        let mut item = json!({
            "type": "diff",
            "path": path,
            "newText": new,
        });
        if let Some(old) = old {
            item["oldText"] = json!(old);
        }
        item
    }

    #[test]
    fn execute_title_never_gains_the_working_directory() {
        let title = enrich_title(
            "python3 greet.py",
            ToolKind::Execute,
            Some("bash"),
            &["/tmp/demo".to_owned()],
            None,
            "/workspace",
        );
        assert_eq!(title, "python3 greet.py");
    }

    #[test]
    fn captured_opencode_write_and_edit_updates_get_paths_and_diff() {
        let fixture = include_str!("../tests/fixtures/opencode_2_4_6_write_edit.jsonl");
        let updates: Vec<Value> = fixture
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("fixture line is json"))
            .collect();
        assert_eq!(updates.len(), 6);

        let write = apply_all(&updates[..3], "/tmp/oc-capture/work");
        assert_eq!(write[0].0, "write");
        assert_eq!(write[0].1, ToolKind::Edit);
        assert_eq!(write[0].2, ToolStatus::Pending);
        assert_eq!(write[1].0, "write notes.txt");
        assert_eq!(write[1].2, ToolStatus::InProgress);
        assert_eq!(write[2].0, "write notes.txt");
        assert_eq!(write[2].2, ToolStatus::Completed);
        assert_eq!(write[2].3, "Created file successfully: notes.txt");

        let edit = apply_all(&updates[3..], "/tmp/oc-capture/work");
        assert_eq!(edit[0].0, "edit");
        assert_eq!(edit[1].0, "edit notes.txt");
        assert_eq!(edit[2].0, "edit notes.txt");
        assert_eq!(
            edit[2].3,
            "--- a/notes.txt\n+++ b/notes.txt\n@@ -1,4 +1,4 @@\n alpha\n-beta\n+BETA\n gamma\n delta\n"
        );
    }

    #[test]
    fn new_file_diff_is_against_empty() {
        let mut state = ToolCallState::default();
        state.apply(
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_1",
                "title": "write",
                "kind": "edit",
                "status": "completed",
                "locations": [{"path": "/work/new.txt"}],
                "content": [diff_entry("/work/new.txt", None, "line one\nline two\n")],
            }),
            "/work",
        );
        assert_eq!(
            state.output,
            "--- a/new.txt\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+line one\n+line two\n"
        );
    }

    #[test]
    fn single_hunk_edit_uses_three_lines_of_context() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let new = "1\n2\n3\nFOUR\n5\n6\n7\n8\n9\n10\n";
        let mut state = ToolCallState::default();
        state.apply(
            &json!({
                "title": "edit",
                "kind": "edit",
                "content": [diff_entry("/work/file.txt", Some(old), new)],
            }),
            "/work",
        );
        assert_eq!(
            state.output,
            "--- a/file.txt\n+++ b/file.txt\n@@ -1,7 +1,7 @@\n 1\n 2\n 3\n-4\n+FOUR\n 5\n 6\n 7\n"
        );
    }

    #[test]
    fn two_hunk_edit_splits_when_gap_exceeds_context() {
        let old: String = (1..=20).map(|n| format!("{n}\n")).collect();
        let new: String = (1..=20)
            .map(|n| match n {
                2 => "two\n".to_string(),
                17 => "seventeen\n".to_string(),
                other => format!("{other}\n"),
            })
            .collect();
        let mut state = ToolCallState::default();
        state.apply(
            &json!({
                "title": "edit",
                "kind": "edit",
                "content": [diff_entry("/work/file.txt", Some(&old), &new)],
            }),
            "/work",
        );
        assert_eq!(
            state.output,
            concat!(
                "--- a/file.txt\n+++ b/file.txt\n",
                "@@ -1,5 +1,5 @@\n 1\n-2\n+two\n 3\n 4\n 5\n",
                "@@ -14,7 +14,7 @@\n 14\n 15\n 16\n-17\n+seventeen\n 18\n 19\n 20\n"
            )
        );
    }

    #[test]
    fn deletion_diff_removes_every_line() {
        let mut state = ToolCallState::default();
        state.apply(
            &json!({
                "title": "edit",
                "kind": "edit",
                "content": [diff_entry("/work/gone.txt", Some("a\nb\nc\n"), "")],
            }),
            "/work",
        );
        assert_eq!(
            state.output,
            "--- a/gone.txt\n+++ b/gone.txt\n@@ -1,3 +0,0 @@\n-a\n-b\n-c\n"
        );
    }

    #[test]
    fn multiple_file_diffs_are_concatenated() {
        let mut state = ToolCallState::default();
        state.apply(
            &json!({
                "title": "edit",
                "kind": "edit",
                "content": [
                    {"type": "content", "content": {"type": "text", "text": "ignored"}},
                    diff_entry("/work/a.txt", Some("old\n"), "new\n"),
                    diff_entry("/work/b.txt", None, "created\n"),
                ],
            }),
            "/work",
        );
        assert_eq!(
            state.output,
            concat!(
                "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new\n",
                "--- a/b.txt\n+++ b/b.txt\n@@ -0,0 +1 @@\n+created\n"
            )
        );
    }

    #[test]
    fn paths_are_relative_only_inside_the_working_directory() {
        let inside = json!({
            "title": "edit",
            "kind": "edit",
            "locations": [{"path": "/work/src/lib.rs"}],
        });
        assert_eq!(apply_all(&[inside], "/work")[0].0, "edit src/lib.rs");

        let outside = json!({
            "title": "edit",
            "kind": "edit",
            "locations": [{"path": "/work2/src/lib.rs"}],
        });
        assert_eq!(
            apply_all(&[outside], "/work")[0].0,
            "edit /work2/src/lib.rs"
        );
    }

    #[test]
    fn multiple_locations_add_more_count() {
        let update = json!({
            "title": "edit",
            "kind": "edit",
            "locations": [
                {"path": "/work/a.txt"},
                {"path": "/work/b.txt"},
                {"path": "/work/c.txt"},
            ],
        });
        assert_eq!(apply_all(&[update], "/work")[0].0, "edit a.txt (+2 more)");
    }

    #[test]
    fn title_already_containing_a_path_is_not_changed() {
        let update = json!({
            "title": "Edit src/lib.rs",
            "kind": "edit",
            "locations": [{"path": "/work/src/lib.rs"}],
        });
        assert_eq!(apply_all(&[update], "/work")[0].0, "Edit src/lib.rs");
    }

    #[test]
    fn execute_call_with_tool_name_title_uses_command() {
        let update = json!({
            "title": "bash",
            "name": "bash",
            "kind": "execute",
            "rawInput": {"command": "cargo test"},
        });
        assert_eq!(apply_all(&[update], "/work")[0].0, "cargo test");

        let titled = json!({
            "title": "Run the tests",
            "kind": "execute",
            "rawInput": {"command": "cargo test"},
        });
        assert_eq!(apply_all(&[titled], "/work")[0].0, "Run the tests");
    }

    #[test]
    fn call_without_locations_or_diffs_is_unchanged() {
        let updates = [
            json!({
                "title": "Run command",
                "kind": "execute",
                "status": "pending",
            }),
            json!({
                "status": "completed",
                "content": [{
                    "type": "content",
                    "content": {"type": "text", "text": "tool output"},
                }],
            }),
        ];
        let snapshots = apply_all(&updates, "/work");
        assert_eq!(snapshots[0].0, "Run command");
        assert_eq!(snapshots[1].0, "Run command");
        assert_eq!(snapshots[1].3, "tool output");
    }

    #[test]
    fn title_is_enriched_once_and_kept_stable() {
        let updates = [
            json!({
                "title": "edit",
                "name": "edit",
                "kind": "edit",
                "status": "pending",
                "locations": [{"path": "/work/a.txt"}],
            }),
            json!({
                "title": "edit something else",
                "kind": "edit",
                "status": "completed",
                "locations": [{"path": "/work/b.txt"}],
            }),
        ];
        let snapshots = apply_all(&updates, "/work");
        assert_eq!(snapshots[0].0, "edit a.txt");
        assert_eq!(snapshots[1].0, "edit a.txt");
    }

    #[test]
    fn large_diff_is_truncated_to_64_kib() {
        let content: String = (0..10_000)
            .map(|index| format!("line {index:05} with enough text to grow\n"))
            .collect();
        let mut state = ToolCallState::default();
        state.apply(
            &json!({
                "title": "edit",
                "kind": "edit",
                "content": [diff_entry("/work/big.txt", None, &content)],
            }),
            "/work",
        );
        assert_eq!(state.output.len(), MAX_TOOL_OUTPUT);
        assert!(
            state
                .output
                .starts_with("--- a/big.txt\n+++ b/big.txt\n@@ -0,0 +1,10000 @@\n")
        );
    }

    #[test]
    fn missing_final_newline_is_marked() {
        let mut state = ToolCallState::default();
        state.apply(
            &json!({
                "title": "edit",
                "kind": "edit",
                "content": [diff_entry("/work/file.txt", Some("a\nb"), "a\nc")],
            }),
            "/work",
        );
        assert_eq!(
            state.output,
            concat!(
                "--- a/file.txt\n+++ b/file.txt\n",
                "@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n",
                "+c\n\\ No newline at end of file\n"
            )
        );
    }
}
