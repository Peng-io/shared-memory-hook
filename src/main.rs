use serde_json::{Value, json};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Client {
    Agy,
    Claude,
    CodeBuddy,
    Qoder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemorySource {
    Qoder,
    Claude,
    CodeBuddy,
}

impl MemorySource {
    fn label(self) -> &'static str {
        match self {
            MemorySource::Qoder => "Qoder",
            MemorySource::Claude => "Claude Code",
            MemorySource::CodeBuddy => "CodeBuddy",
        }
    }
}

struct MemorySection {
    source: MemorySource,
    dir: String,
    memory_dir: PathBuf,
    content: String,
}

fn parse_client_name(raw: &str) -> Option<Client> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "agy" | "antigravity" => Some(Client::Agy),
        "claude" | "claude-code" | "claudecode" => Some(Client::Claude),
        "codebuddy" | "codebuddy-code" | "cb" => Some(Client::CodeBuddy),
        "qoder" | "qodercli" => Some(Client::Qoder),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClientArg {
    Absent,
    Valid(Client),
    Invalid(String),
    MissingValue,
}

fn parse_client_arg<I, S>(args: I) -> ClientArg
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let _bin = iter.next();
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--client" {
            return match iter.next() {
                Some(val) => match parse_client_name(val.as_ref()) {
                    Some(client) => ClientArg::Valid(client),
                    None => ClientArg::Invalid(val.as_ref().to_owned()),
                },
                None => ClientArg::MissingValue,
            };
        } else if let Some(val) = s.strip_prefix("--client=") {
            return match parse_client_name(val) {
                Some(client) => ClientArg::Valid(client),
                None => ClientArg::Invalid(val.to_owned()),
            };
        }
    }
    ClientArg::Absent
}

fn detect_client_from_transcript(path: &str) -> Option<Client> {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    if normalized.contains("/.claude/") {
        Some(Client::Claude)
    } else if normalized.contains("/.codebuddy/") {
        Some(Client::CodeBuddy)
    } else if normalized.contains("/.qoder/") {
        Some(Client::Qoder)
    } else if normalized.contains("/.gemini/") {
        Some(Client::Agy)
    } else {
        None
    }
}

fn detect_client(cli_override: Option<Client>, input: &Value) -> Client {
    if let Some(client) = cli_override {
        return client;
    }

    for key in ["transcript_path", "transcriptPath"] {
        if let Some(path) = input.get(key).and_then(Value::as_str)
            && let Some(client) = detect_client_from_transcript(path)
        {
            return client;
        }
    }

    if input.get("hookEventName").is_some()
        || input.get("conversationId").is_some()
        || input.get("workspacePaths").is_some()
    {
        return Client::Agy;
    }

    Client::Claude
}

fn sources_for_client(client: Client) -> &'static [MemorySource] {
    match client {
        Client::Agy => &[
            MemorySource::Qoder,
            MemorySource::Claude,
            MemorySource::CodeBuddy,
        ],
        Client::Claude => &[MemorySource::Qoder, MemorySource::CodeBuddy],
        Client::CodeBuddy => &[MemorySource::Qoder, MemorySource::Claude],
        Client::Qoder => &[MemorySource::Claude, MemorySource::CodeBuddy],
    }
}

fn normalize_windows_verbatim(raw: &str) -> String {
    if cfg!(windows) {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{}", rest);
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return rest.to_owned();
        }
    }
    raw.to_owned()
}

fn normalize_workspace_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    // Windows 下剥离 \\?\ 扩展前缀，并将经 Git Bash 传入的 /d/... 还原为盘符路径
    let stripped = normalize_windows_verbatim(trimmed);
    let converted = convert_msys_drive_path(&stripped);
    let path = Path::new(&converted);
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };

    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }

    let mut out = normalize_windows_verbatim(&normalized.to_string_lossy());
    if cfg!(windows) {
        out = out.replace('/', "\\");
        while out.len() > 3 && out.ends_with('\\') {
            out.pop();
        }
        let bytes = out.as_bytes();
        if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_lowercase() {
            let upper = (bytes[0] as char).to_ascii_uppercase();
            out.replace_range(0..1, &upper.to_string());
        }
    } else {
        while out.len() > 1 && out.ends_with('/') {
            out.pop();
        }
    }
    out
}

fn to_qoder_or_claude_slug(dir_path: &str) -> String {
    dir_path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn djb2_base36(input: &str) -> String {
    let mut hash: u32 = 5381;
    for &b in input.as_bytes() {
        hash = hash.wrapping_mul(33) ^ u32::from(b);
    }
    if hash == 0 {
        return String::from("0");
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut buf = Vec::new();
    let mut n = hash;
    while n > 0 {
        buf.push(DIGITS[(n % 36) as usize] as char);
        n /= 36;
    }
    buf.into_iter().rev().collect()
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &s[..end]
}

fn to_codebuddy_slug(dir_path: &str) -> String {
    // CodeBuddy 对 Windows 盘符统一转为小写后再压缩路径
    let mut canonical = dir_path.to_owned();
    let bytes = canonical.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_uppercase() {
        let lower = (bytes[0] as char).to_ascii_lowercase();
        canonical.replace_range(0..1, &lower.to_string());
    }

    let mut base = String::with_capacity(canonical.len());
    let mut prev_dash = false;
    for ch in canonical.chars() {
        let mapped = if matches!(ch, '/' | '\\' | ':') {
            '-'
        } else {
            ch
        };
        if mapped == '-' {
            if !prev_dash {
                base.push('-');
                prev_dash = true;
            }
        } else {
            base.push(mapped);
            prev_dash = false;
        }
    }
    let trimmed = base.trim_matches('-');
    if trimmed.len() <= 255 {
        return trimmed.to_owned();
    }
    format!(
        "{}-{}",
        truncate_utf8_bytes(trimmed, 180),
        djb2_base36(trimmed)
    )
}

fn resolve_memory_dirs(home: &Path, source: MemorySource, dir_path: &str) -> Vec<PathBuf> {
    match source {
        MemorySource::Qoder => vec![
            home.join(".qoder")
                .join("projects")
                .join(to_qoder_or_claude_slug(dir_path))
                .join("memory"),
        ],
        MemorySource::Claude => vec![
            home.join(".claude")
                .join("projects")
                .join(to_qoder_or_claude_slug(dir_path))
                .join("memory"),
        ],
        MemorySource::CodeBuddy => {
            let slug = to_codebuddy_slug(dir_path);
            let primary = home
                .join(".codebuddy")
                .join("projects")
                .join(&slug)
                .join("memory");
            let legacy = home.join(".codebuddy").join("memories").join(&slug);
            vec![primary, legacy]
        }
    }
}

fn is_markdown_heading(line: &str) -> bool {
    let rest = line.trim_start_matches('#');
    rest.len() < line.len() && (rest.is_empty() || rest.starts_with(char::is_whitespace))
}

fn has_effective_content(markdown: &str) -> bool {
    markdown.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty() && !is_markdown_heading(trimmed)
    })
}

fn home_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        if let Some(p) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(p));
        }
        if let (Some(drive), Some(path)) = (env::var_os("HOMEDRIVE"), env::var_os("HOMEPATH")) {
            let mut full = drive;
            full.push(path);
            if !full.is_empty() {
                return Some(PathBuf::from(full));
            }
        }
    }
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn convert_msys_drive_path(raw: &str) -> String {
    if cfg!(windows) {
        let bytes = raw.as_bytes();
        if bytes.len() >= 2 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() {
            if bytes.len() == 2 {
                return format!("{}:\\", (bytes[1] as char).to_ascii_uppercase());
            }
            if bytes[2] == b'/' {
                return format!(
                    "{}:\\{}",
                    (bytes[1] as char).to_ascii_uppercase(),
                    &raw[3..]
                );
            }
        }
    }
    raw.to_owned()
}

fn dedup_key(s: &str) -> String {
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s.to_owned()
    }
}

fn resolve_path_relative_to(base: &Path, raw: &str) -> PathBuf {
    let stripped = normalize_windows_verbatim(raw.trim());
    let converted = convert_msys_drive_path(&stripped);
    let path = Path::new(&converted);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    PathBuf::from(normalize_workspace_path(&joined.to_string_lossy()))
}

fn resolve_worktree_main_root(worktree_root: &Path, dot_git_file: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string(dot_git_file).ok()?;
    let gitdir_val = raw
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let gitdir = resolve_path_relative_to(worktree_root, gitdir_val);

    // Git linked worktree 的 gitdir 下存在 commondir 文件指向主仓库 .git
    let commondir_file = gitdir.join("commondir");
    if let Ok(common_raw) = fs::read_to_string(&commondir_file) {
        let common_val = common_raw.trim();
        if !common_val.is_empty() {
            let common_git_dir = resolve_path_relative_to(&gitdir, common_val);
            if common_git_dir.file_name().is_some_and(|n| n == ".git") {
                return common_git_dir.parent().map(Path::to_path_buf);
            }
        }
    }

    // 兜底识别 <main>/.git/worktrees/<name> 目录结构
    let parent = gitdir.parent()?;
    if parent.file_name().is_some_and(|n| n == "worktrees") {
        let main_git = parent.parent()?;
        if main_git.file_name().is_some_and(|n| n == ".git") {
            return main_git.parent().map(Path::to_path_buf);
        }
    }
    None
}

fn find_git_repo_roots(dir: &str) -> Vec<String> {
    let start = Path::new(dir);
    if !start.is_dir() {
        return Vec::new();
    }
    for ancestor in start.ancestors() {
        let dot_git = ancestor.join(".git");
        if !dot_git.exists() {
            continue;
        }
        let mut roots = Vec::new();
        let top = normalize_workspace_path(&ancestor.to_string_lossy());
        if !top.is_empty() {
            roots.push(top);
        }
        if dot_git.is_file()
            && let Some(main_root) = resolve_worktree_main_root(ancestor, &dot_git)
        {
            let norm_main = normalize_workspace_path(&main_root.to_string_lossy());
            if !norm_main.is_empty() {
                roots.push(norm_main);
            }
        }
        return roots;
    }
    Vec::new()
}

fn collect_candidate_dirs(input: &Value, fallback_cwd: Option<&str>) -> Vec<String> {
    let mut raw_list: Vec<String> = Vec::new();
    if let Some(arr) = input.get("workspacePaths").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    raw_list.push(trimmed.to_owned());
                }
            }
        }
    }
    if let Some(cwd) = input.get("cwd").and_then(Value::as_str) {
        let trimmed = cwd.trim();
        if !trimmed.is_empty() {
            raw_list.push(trimmed.to_owned());
        }
    }

    if raw_list.is_empty()
        && let Some(fallback) = fallback_cwd
    {
        let trimmed = fallback.trim();
        if !trimmed.is_empty() {
            raw_list.push(trimmed.to_owned());
        }
    }

    let mut seen = HashSet::new();
    let mut dirs = Vec::new();
    for raw in &raw_list {
        let normalized = normalize_workspace_path(raw);
        if normalized.is_empty() {
            continue;
        }
        if seen.insert(dedup_key(&normalized)) {
            dirs.push(normalized.clone());
        }
        // 在 Git 子目录或 worktree 启动时补充仓库根目录，对齐 Claude Code 的 auto-memory 作用域
        for root in find_git_repo_roots(&normalized) {
            if seen.insert(dedup_key(&root)) {
                dirs.push(root);
            }
        }
    }
    dirs
}

fn fallback_env_vars_for_client(client: Client) -> &'static [&'static str] {
    match client {
        Client::Claude => &["CLAUDE_PROJECT_DIR", "CODEBUDDY_PROJECT_DIR"],
        Client::CodeBuddy => &["CODEBUDDY_PROJECT_DIR", "CLAUDE_PROJECT_DIR"],
        Client::Qoder => &[
            "QODER_PROJECT_DIR",
            "CLAUDE_PROJECT_DIR",
            "CODEBUDDY_PROJECT_DIR",
        ],
        Client::Agy => &[],
    }
}

fn default_fallback_cwd_with<F>(
    client: Client,
    mut get_env: F,
    current_dir: Option<String>,
) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    for &var in fallback_env_vars_for_client(client) {
        if let Some(val) = get_env(var)
            && !val.trim().is_empty()
        {
            return Some(val);
        }
    }
    // agy 执行 Hook 时进程 cwd 为 hooks.json 所在目录（如 ~/.gemini/config），不可冒充工作区
    if client == Client::Agy {
        return None;
    }
    current_dir.filter(|s| !s.trim().is_empty())
}

fn default_fallback_cwd(client: Client) -> Option<String> {
    let cwd = env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    default_fallback_cwd_with(client, |k| env::var(k).ok(), cwd)
}

fn collect_sections(
    candidates: &[String],
    home: &Path,
    sources: &[MemorySource],
) -> Vec<MemorySection> {
    let mut seen_files = HashSet::new();
    let mut sections = Vec::new();

    for dir in candidates {
        for &source in sources {
            for memory_dir in resolve_memory_dirs(home, source, dir) {
                let memory_file = memory_dir.join("MEMORY.md");
                let file_key = dedup_key(&memory_file.to_string_lossy());
                if seen_files.contains(&file_key) || !memory_file.is_file() {
                    continue;
                }

                let Ok(raw_content) = fs::read_to_string(&memory_file) else {
                    continue;
                };
                let content = raw_content.trim_start_matches('\u{feff}').trim().to_owned();
                if !has_effective_content(&content) {
                    continue;
                }

                seen_files.insert(file_key);
                sections.push(MemorySection {
                    source,
                    dir: dir.clone(),
                    memory_dir,
                    content,
                });
                break;
            }
        }
    }

    sections
}

fn max_output_chars(client: Client) -> usize {
    match client {
        // Claude Code 对 SessionStart additionalContext 有 10,000 字符截断上限，预留安全余量
        Client::Claude => 9_500,
        Client::CodeBuddy | Client::Qoder | Client::Agy => 24_000,
    }
}

fn truncate_chars_preserve_lines(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }

    let mut cut_byte = 0;
    let mut last_newline_byte = None;
    for (count, (byte_idx, ch)) in text.char_indices().enumerate() {
        if count == max_chars {
            cut_byte = byte_idx;
            break;
        }
        if ch == '\n' {
            last_newline_byte = Some(byte_idx);
        }
    }

    let end = match last_newline_byte {
        Some(nl) if nl > 0 => nl,
        _ => cut_byte,
    };
    text[..end].trim_end().to_owned()
}

fn allocate_char_budgets(lengths: &[usize], total_budget: usize) -> Vec<usize> {
    let n = lengths.len();
    let mut budgets = vec![0; n];
    if n == 0 || total_budget == 0 {
        return budgets;
    }

    let mut remaining_indices: Vec<usize> = (0..n).collect();
    let mut remaining_budget = total_budget;

    while !remaining_indices.is_empty() {
        let fair_share = remaining_budget / remaining_indices.len();
        let mut progressed = false;
        let mut next_remaining = Vec::new();
        for idx in remaining_indices {
            if lengths[idx] <= fair_share {
                budgets[idx] = lengths[idx];
                remaining_budget = remaining_budget.saturating_sub(lengths[idx]);
                progressed = true;
            } else {
                next_remaining.push(idx);
            }
        }
        if !progressed {
            let count = next_remaining.len();
            let base = remaining_budget / count;
            let extra = remaining_budget % count;
            for (pos, idx) in next_remaining.into_iter().enumerate() {
                budgets[idx] = base + usize::from(pos < extra);
            }
            break;
        }
        remaining_indices = next_remaining;
    }

    budgets
}

fn format_memory_message(
    sections: &[MemorySection],
    multi_workspace: bool,
    max_chars: usize,
) -> String {
    const DOC_HEADER: &str = "# 跨工具项目记忆索引\n";

    let headers: Vec<String> = sections
        .iter()
        .map(|s| {
            let title = if multi_workspace {
                format!("\n## {} 项目记忆 ({})\n\n", s.source.label(), s.dir)
            } else {
                format!("\n## {} 项目记忆\n\n", s.source.label())
            };
            format!(
                "{title}以下索引中的相对路径均位于 `{}{}`，命中相关主题时按该目录下的完整路径按需读取对应 `.md` 文件。\n\n",
                s.memory_dir.display(),
                MAIN_SEPARATOR
            )
        })
        .collect();

    let mut full = String::from(DOC_HEADER);
    for (header, section) in headers.iter().zip(sections) {
        full.push_str(header);
        full.push_str(&section.content);
        full.push('\n');
    }
    let full_trimmed = full.trim_end().to_owned();
    if full_trimmed.chars().count() <= max_chars {
        return full_trimmed;
    }

    let notices: Vec<String> = sections
        .iter()
        .map(|s| {
            format!(
                "\n\n...（索引超出长度预算已截断，完整条目请直接读取 `{}`）",
                s.memory_dir.join("MEMORY.md").display()
            )
        })
        .collect();

    let fixed_overhead: usize = DOC_HEADER.chars().count()
        + headers.iter().map(|h| h.chars().count()).sum::<usize>()
        + sections.len(); // 每段末尾换行

    // 保守按全部段预留截断提示开销，确保裁剪后总长度严格不超 max_chars
    let notice_overhead: usize = notices.iter().map(|n| n.chars().count()).sum();
    let content_budget = max_chars.saturating_sub(fixed_overhead + notice_overhead);
    let content_lens: Vec<usize> = sections.iter().map(|s| s.content.chars().count()).collect();
    let budgets = allocate_char_budgets(&content_lens, content_budget);

    let mut out = String::from(DOC_HEADER);
    for ((header, section), (budget, notice)) in headers
        .iter()
        .zip(sections)
        .zip(budgets.into_iter().zip(notices.iter()))
    {
        out.push_str(header);
        if section.content.chars().count() <= budget {
            out.push_str(&section.content);
        } else {
            let truncated = truncate_chars_preserve_lines(&section.content, budget);
            out.push_str(&truncated);
            out.push_str(notice);
        }
        out.push('\n');
    }

    let result = out.trim_end().to_owned();
    if result.chars().count() <= max_chars {
        result
    } else {
        truncate_chars_preserve_lines(&result, max_chars)
    }
}

fn format_client_output(client: Client, body: String) -> Value {
    match client {
        Client::Agy => json!({
            "injectSteps": [
                {
                    "systemMessage": {
                        "systemMessage": body
                    }
                }
            ]
        }),
        Client::Claude | Client::CodeBuddy | Client::Qoder => json!({
            "hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": body
            }
        }),
    }
}

fn run_with_home_and_fallback<F>(
    raw_stdin: &str,
    home: &Path,
    cli_override: Option<Client>,
    fallback_provider: F,
) -> Value
where
    F: FnOnce(Client) -> Option<String>,
{
    let trimmed = raw_stdin.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return json!({});
    }
    let Ok(input) = serde_json::from_str::<Value>(trimmed) else {
        return json!({});
    };

    let client = detect_client(cli_override, &input);
    let fallback = fallback_provider(client);
    let candidates = collect_candidate_dirs(&input, fallback.as_deref());
    let sections = collect_sections(&candidates, home, sources_for_client(client));
    if sections.is_empty() {
        return json!({});
    }

    let body = format_memory_message(&sections, candidates.len() > 1, max_output_chars(client));
    format_client_output(client, body)
}

#[cfg(test)]
fn run_with_home(
    raw_stdin: &str,
    home: &Path,
    cli_override: Option<Client>,
    fallback_cwd: Option<&str>,
) -> Value {
    run_with_home_and_fallback(raw_stdin, home, cli_override, |_| {
        fallback_cwd.map(str::to_owned)
    })
}

fn main() {
    let cli_override = match parse_client_arg(env::args()) {
        ClientArg::Valid(client) => Some(client),
        ClientArg::Absent => None,
        ClientArg::Invalid(raw) => {
            eprintln!(
                "shared-memory-hook: 无法识别的 --client 值 {:?}（支持 agy/claude/codebuddy/qoder），已回退自动推断",
                raw
            );
            None
        }
        ClientArg::MissingValue => {
            eprintln!("shared-memory-hook: --client 缺少参数值，已回退自动推断");
            None
        }
    };

    let mut raw = String::new();
    let _ = io::stdin().read_to_string(&mut raw);

    let output = match home_dir() {
        Some(home) => run_with_home_and_fallback(&raw, &home, cli_override, default_fallback_cwd),
        None => json!({}),
    };

    let mut stdout = io::stdout().lock();
    let _ = serde_json::to_writer(&mut stdout, &output);
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ops::Deref;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before epoch")
                .as_nanos();
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = env::temp_dir().join(format!(
                "shared-memory-hook-test-{}-{}-{}-{}",
                label,
                std::process::id(),
                nanos,
                seq
            ));
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl Deref for TempDirGuard {
        type Target = Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn slugs_match_each_tool_convention() {
        assert_eq!(
            to_qoder_or_claude_slug(r"D:\work\my-project"),
            "D--work-my-project"
        );
        assert_eq!(to_qoder_or_claude_slug(r"D:\work\my app"), "D--work-my-app");
        assert_eq!(
            to_qoder_or_claude_slug(r"D:\work\my-project\sub.pkg"),
            "D--work-my-project-sub-pkg"
        );

        assert_eq!(
            to_codebuddy_slug(r"D:\work\my-project"),
            "d-work-my-project"
        );
        assert_eq!(
            to_codebuddy_slug(r"C:\Users\alice\.codebuddy"),
            "c-Users-alice-.codebuddy"
        );
        assert_eq!(to_codebuddy_slug(r"D:\work\my app"), "d-work-my app");
    }

    #[test]
    fn codebuddy_long_slug_truncates_with_djb2_base36() {
        let long_path = format!(r"D:\{}", "a".repeat(300));
        let slug = to_codebuddy_slug(&long_path);
        assert!(slug.len() <= 190);
        assert!(slug.starts_with(&format!("d-{}", "a".repeat(178))));
        assert!(slug.contains('-'));
    }

    #[test]
    fn client_detection_prefers_flag_then_transcript_then_schema() {
        assert_eq!(
            parse_client_arg(["bin", "--client", "codebuddy"]),
            ClientArg::Valid(Client::CodeBuddy)
        );
        assert_eq!(
            parse_client_arg(["bin", "--client=claude"]),
            ClientArg::Valid(Client::Claude)
        );
        assert_eq!(
            parse_client_arg(["bin", "--client=qodre"]),
            ClientArg::Invalid(String::from("qodre"))
        );
        assert_eq!(
            parse_client_arg(["bin", "--client"]),
            ClientArg::MissingValue
        );
        assert_eq!(parse_client_arg(["bin"]), ClientArg::Absent);

        let claude_in = json!({
            "hook_event_name": "SessionStart",
            "transcript_path": r"C:\Users\alice\.claude\projects\d\abc.jsonl",
            "cwd": r"D:\work\my-project"
        });
        assert_eq!(detect_client(None, &claude_in), Client::Claude);

        let cb_in = json!({
            "hook_event_name": "SessionStart",
            "transcript_path": r"C:\Users\alice\.codebuddy\projects\d\abc.jsonl",
            "cwd": r"D:\work\my-project"
        });
        assert_eq!(detect_client(None, &cb_in), Client::CodeBuddy);

        let agy_in = json!({
            "hookEventName": "SessionStart",
            "conversationId": "uuid",
            "workspacePaths": [r"D:\work\my-project"]
        });
        assert_eq!(detect_client(None, &agy_in), Client::Agy);

        assert_eq!(
            detect_client(Some(Client::CodeBuddy), &claude_in),
            Client::CodeBuddy
        );
    }

    #[test]
    fn effective_content_skips_heading_only_placeholders() {
        assert!(!has_effective_content(""));
        assert!(!has_effective_content("# Memory Index"));
        assert!(!has_effective_content("# Memory Index\n\n## Empty\n"));
        assert!(has_effective_content("# Memory Index\n- [foo](foo.md)"));
    }

    #[test]
    fn each_client_excludes_its_own_memory_and_uses_native_output_format() {
        let home = TempDirGuard::new("matrix");
        let ws = if cfg!(windows) {
            r"D:\work\my-project"
        } else {
            "/work/my-project"
        };

        let qoder_dir = resolve_memory_dirs(&home, MemorySource::Qoder, ws)[0].clone();
        let claude_dir = resolve_memory_dirs(&home, MemorySource::Claude, ws)[0].clone();
        let cb_dir = resolve_memory_dirs(&home, MemorySource::CodeBuddy, ws)[0].clone();
        fs::create_dir_all(&qoder_dir).unwrap();
        fs::create_dir_all(&claude_dir).unwrap();
        fs::create_dir_all(&cb_dir).unwrap();

        fs::write(
            qoder_dir.join("MEMORY.md"),
            "\u{feff}- [Q](q.md) — qoder entry\n",
        )
        .unwrap();
        fs::write(claude_dir.join("MEMORY.md"), "- [C](c.md) — claude entry\n").unwrap();
        fs::write(cb_dir.join("MEMORY.md"), "- [B](b.md) — codebuddy entry\n").unwrap();

        let agy_in = json!({
            "hookEventName": "SessionStart",
            "cwd": ws,
            "workspacePaths": [ws]
        })
        .to_string();
        let agy_out = run_with_home(&format!("\u{feff}{agy_in}"), &home, Some(Client::Agy), None);
        let agy_msg = agy_out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("agy injectSteps");
        assert!(agy_msg.contains("qoder entry"));
        assert!(agy_msg.contains("claude entry"));
        assert!(agy_msg.contains("codebuddy entry"));
        assert!(!agy_msg.contains('\u{feff}'));

        let claude_in = json!({
            "hook_event_name": "SessionStart",
            "source": "startup",
            "transcript_path": home.join(".claude").join("projects").join("x").join("a.jsonl"),
            "cwd": ws
        })
        .to_string();
        let claude_out = run_with_home(&claude_in, &home, None, None);
        assert_eq!(
            claude_out["hookSpecificOutput"]["hookEventName"],
            "SessionStart"
        );
        let claude_ctx = claude_out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("claude additionalContext");
        assert!(claude_ctx.contains("qoder entry"));
        assert!(claude_ctx.contains("codebuddy entry"));
        assert!(!claude_ctx.contains("claude entry"));

        let cb_in = json!({
            "hook_event_name": "SessionStart",
            "source": "startup",
            "transcript_path": home.join(".codebuddy").join("projects").join("x").join("a.jsonl")
        })
        .to_string();
        let cb_fallback = if cfg!(windows) {
            "/d/work/my-project"
        } else {
            ws
        };
        let cb_out = run_with_home(&cb_in, &home, None, Some(cb_fallback));
        let cb_ctx = cb_out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("codebuddy additionalContext");
        assert!(cb_ctx.contains("qoder entry"));
        assert!(cb_ctx.contains("claude entry"));
        assert!(!cb_ctx.contains("codebuddy entry"));

        let qoder_in = json!({
            "hook_event_name": "SessionStart",
            "cwd": ws
        })
        .to_string();
        let qoder_out = run_with_home(&qoder_in, &home, Some(Client::Qoder), None);
        let qoder_ctx = qoder_out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("qoder additionalContext");
        assert!(!qoder_ctx.contains("qoder entry"));
        assert!(qoder_ctx.contains("claude entry"));
        assert!(qoder_ctx.contains("codebuddy entry"));

        assert_eq!(
            run_with_home("not-json", &home, Some(Client::Claude), Some(ws)),
            json!({})
        );
    }

    #[test]
    fn codebuddy_legacy_fallback_handles_empty_or_placeholder_primary() {
        let home = TempDirGuard::new("cb-legacy");
        let ws = if cfg!(windows) {
            r"D:\work\legacy-proj"
        } else {
            "/work/legacy-proj"
        };
        let dirs = resolve_memory_dirs(&home, MemorySource::CodeBuddy, ws);
        let primary_dir = &dirs[0];
        let legacy_dir = &dirs[1];

        // 1. primary 目录存在但无 MEMORY.md，仍应回退到 legacy
        fs::create_dir_all(primary_dir).unwrap();
        fs::create_dir_all(legacy_dir).unwrap();
        fs::write(legacy_dir.join("MEMORY.md"), "- [L](l.md) — legacy cb\n").unwrap();

        let claude_in = json!({
            "hook_event_name": "SessionStart",
            "cwd": ws
        })
        .to_string();
        let out = run_with_home(&claude_in, &home, Some(Client::Claude), None);
        let ctx = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("legacy additionalContext when primary empty");
        assert!(ctx.contains("legacy cb"));
        assert!(ctx.contains(&legacy_dir.to_string_lossy().into_owned()));

        // 2. primary 存在但仅有标题占位，仍应回退到 legacy
        fs::write(primary_dir.join("MEMORY.md"), "# Memory Index\n").unwrap();
        let out2 = run_with_home(&claude_in, &home, Some(Client::Claude), None);
        let ctx2 = out2["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("legacy additionalContext when primary placeholder");
        assert!(ctx2.contains("legacy cb"));

        // 3. primary 有真实内容后优先使用 primary，不重复注入 legacy
        fs::write(primary_dir.join("MEMORY.md"), "- [P](p.md) — primary cb\n").unwrap();
        let out3 = run_with_home(&claude_in, &home, Some(Client::Claude), None);
        let ctx3 = out3["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("primary additionalContext");
        assert!(ctx3.contains("primary cb"));
        assert!(!ctx3.contains("legacy cb"));
    }

    #[test]
    fn git_subdir_and_worktree_resolve_repo_root_memory() {
        let sandbox = TempDirGuard::new("git-root");
        let home = sandbox.join("home");
        let main_repo = sandbox.join("repo");
        let subdir = main_repo.join("crates").join("core");
        fs::create_dir_all(main_repo.join(".git").join("worktrees").join("feat")).unwrap();
        fs::create_dir_all(&subdir).unwrap();
        fs::write(
            main_repo
                .join(".git")
                .join("worktrees")
                .join("feat")
                .join("commondir"),
            "../..\n",
        )
        .unwrap();

        // linked worktree
        let worktree = sandbox.join("repo-feat");
        let wt_sub = worktree.join("src");
        fs::create_dir_all(&wt_sub).unwrap();
        fs::write(
            worktree.join(".git"),
            format!(
                "gitdir: {}\n",
                main_repo
                    .join(".git")
                    .join("worktrees")
                    .join("feat")
                    .display()
            ),
        )
        .unwrap();

        // submodule 不应向上越界到主仓库
        let submod = sandbox.join("submod");
        fs::create_dir_all(&submod).unwrap();
        fs::write(
            submod.join(".git"),
            format!(
                "gitdir: {}\n",
                main_repo
                    .join(".git")
                    .join("modules")
                    .join("submod")
                    .display()
            ),
        )
        .unwrap();

        let main_repo_norm = normalize_workspace_path(&main_repo.to_string_lossy());
        let claude_dir =
            resolve_memory_dirs(&home, MemorySource::Claude, &main_repo_norm)[0].clone();
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("MEMORY.md"),
            "- [Root](root.md) — repo root memory\n",
        )
        .unwrap();

        // 从子目录启动 agy，应读到仓库根的 Claude 记忆
        let sub_in = json!({
            "hookEventName": "SessionStart",
            "workspacePaths": [subdir.to_string_lossy()]
        })
        .to_string();
        let sub_out = run_with_home(&sub_in, &home, Some(Client::Agy), None);
        let sub_msg = sub_out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("subdir agy output");
        assert!(sub_msg.contains("repo root memory"));

        // 从 linked worktree 子目录启动 agy，应读到主仓库根的 Claude 记忆
        let wt_in = json!({
            "hookEventName": "SessionStart",
            "workspacePaths": [wt_sub.to_string_lossy()]
        })
        .to_string();
        let wt_out = run_with_home(&wt_in, &home, Some(Client::Agy), None);
        let wt_msg = wt_out["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("worktree agy output");
        assert!(wt_msg.contains("repo root memory"));

        // submodule 不应穿透读到主仓库记忆
        let sm_in = json!({
            "hookEventName": "SessionStart",
            "workspacePaths": [submod.to_string_lossy()]
        })
        .to_string();
        assert_eq!(
            run_with_home(&sm_in, &home, Some(Client::Agy), None),
            json!({})
        );
    }

    #[test]
    fn fallback_cwd_respects_client_env_priority_and_agy_skips_process_cwd() {
        let mut envs = HashMap::new();
        envs.insert("CLAUDE_PROJECT_DIR", "/proj/claude");
        envs.insert("CODEBUDDY_PROJECT_DIR", "/proj/codebuddy");
        envs.insert("QODER_PROJECT_DIR", "/proj/qoder");

        let lookup = |k: &str| envs.get(k).map(|v| (*v).to_owned());
        assert_eq!(
            default_fallback_cwd_with(Client::Claude, lookup, Some("/proc/cwd".into())),
            Some("/proj/claude".into())
        );
        assert_eq!(
            default_fallback_cwd_with(Client::CodeBuddy, lookup, Some("/proc/cwd".into())),
            Some("/proj/codebuddy".into())
        );
        assert_eq!(
            default_fallback_cwd_with(Client::Qoder, lookup, Some("/proc/cwd".into())),
            Some("/proj/qoder".into())
        );
        assert_eq!(
            default_fallback_cwd_with(Client::Agy, lookup, Some("/home/u/.gemini/config".into())),
            None
        );
    }

    #[test]
    fn budget_truncation_keeps_short_section_and_respects_limit() {
        let long_lines: String = (0..120)
            .map(|i| format!("- [Item {i}](item-{i}.md) — {}", "x".repeat(40)))
            .collect::<Vec<_>>()
            .join("\n");
        let short_content = String::from("- [Short](short.md) — must stay intact");

        let sections = vec![
            MemorySection {
                source: MemorySource::Qoder,
                dir: String::from("/work/proj"),
                memory_dir: PathBuf::from("/home/.qoder/projects/p/memory"),
                content: long_lines,
            },
            MemorySection {
                source: MemorySource::CodeBuddy,
                dir: String::from("/work/proj"),
                memory_dir: PathBuf::from("/home/.codebuddy/projects/p/memory"),
                content: short_content.clone(),
            },
        ];

        let max_chars = 1_200;
        let out = format_memory_message(&sections, false, max_chars);
        assert!(out.chars().count() <= max_chars);
        assert!(out.contains(&short_content));
        assert!(out.contains("索引超出长度预算已截断"));
        assert!(out.contains("MEMORY.md"));
    }

    #[test]
    fn msys_and_verbatim_paths_normalize_on_windows() {
        if cfg!(windows) {
            assert_eq!(
                normalize_workspace_path("/d/work/my-project"),
                r"D:\work\my-project"
            );
            assert_eq!(
                normalize_workspace_path("/d/work/my app/"),
                r"D:\work\my app"
            );
            assert_eq!(
                normalize_workspace_path(r"\\?\d:\work\my-project\"),
                r"D:\work\my-project"
            );
            assert_eq!(
                normalize_workspace_path(r"\\?\UNC\server\share\proj\"),
                r"\\server\share\proj"
            );
        }
    }
}
