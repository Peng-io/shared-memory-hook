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

fn parse_client_arg<I, S>(args: I) -> Option<Client>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let _bin = iter.next();
    while let Some(arg) = iter.next() {
        let s = arg.as_ref();
        if s == "--client" {
            if let Some(val) = iter.next() {
                return parse_client_name(val.as_ref());
            }
        } else if let Some(val) = s.strip_prefix("--client=") {
            return parse_client_name(val);
        }
    }
    None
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

fn normalize_workspace_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    // Windows 下经 Git Bash 启动的 Hook 环境变量可能携带 /d/... 格式路径
    let converted = convert_msys_drive_path(trimmed);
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

    let mut out = normalized.to_string_lossy().into_owned();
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

fn resolve_memory_dir(home: &Path, source: MemorySource, dir_path: &str) -> PathBuf {
    match source {
        MemorySource::Qoder => home
            .join(".qoder")
            .join("projects")
            .join(to_qoder_or_claude_slug(dir_path))
            .join("memory"),
        MemorySource::Claude => home
            .join(".claude")
            .join("projects")
            .join(to_qoder_or_claude_slug(dir_path))
            .join("memory"),
        MemorySource::CodeBuddy => {
            let slug = to_codebuddy_slug(dir_path);
            let primary = home
                .join(".codebuddy")
                .join("projects")
                .join(&slug)
                .join("memory");
            let legacy = home.join(".codebuddy").join("memories").join(&slug);
            if !primary.exists() && legacy.exists() {
                legacy
            } else {
                primary
            }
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
            dirs.push(normalized);
        }
    }
    dirs
}

fn default_fallback_cwd() -> Option<String> {
    for var in ["CODEBUDDY_PROJECT_DIR", "CLAUDE_PROJECT_DIR"] {
        if let Ok(val) = env::var(var)
            && !val.trim().is_empty()
        {
            return Some(val);
        }
    }
    env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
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
            let memory_dir = resolve_memory_dir(home, source, dir);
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
        }
    }

    sections
}

fn format_memory_message(sections: &[MemorySection], multi_workspace: bool) -> String {
    let mut out = String::from("# 跨工具项目记忆索引\n");
    for s in sections {
        if multi_workspace {
            out.push_str(&format!(
                "\n## {} 项目记忆 ({})\n\n",
                s.source.label(),
                s.dir
            ));
        } else {
            out.push_str(&format!("\n## {} 项目记忆\n\n", s.source.label()));
        }
        out.push_str(&format!(
            "以下索引中的相对路径均位于 `{}{}`，命中相关主题时按该目录下的完整路径按需读取对应 `.md` 文件。\n\n{}\n",
            s.memory_dir.display(),
            MAIN_SEPARATOR,
            s.content
        ));
    }
    out.trim_end().to_owned()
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

fn run_with_home(
    raw_stdin: &str,
    home: &Path,
    cli_override: Option<Client>,
    fallback_cwd: Option<&str>,
) -> Value {
    let trimmed = raw_stdin.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    let Ok(input) = serde_json::from_str::<Value>(trimmed) else {
        return json!({});
    };

    let client = detect_client(cli_override, &input);
    let candidates = collect_candidate_dirs(&input, fallback_cwd);
    let sections = collect_sections(&candidates, home, sources_for_client(client));
    if sections.is_empty() {
        return json!({});
    }

    let body = format_memory_message(&sections, candidates.len() > 1);
    format_client_output(client, body)
}

fn main() {
    let cli_override = parse_client_arg(env::args());

    let mut raw = String::new();
    let _ = io::stdin().read_to_string(&mut raw);

    let fallback = default_fallback_cwd();
    let output = match home_dir() {
        Some(home) => run_with_home(&raw, &home, cli_override, fallback.as_deref()),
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
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_home(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before epoch")
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "shared-memory-hook-test-{}-{}-{}",
            label,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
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
            Some(Client::CodeBuddy)
        );
        assert_eq!(
            parse_client_arg(["bin", "--client=claude"]),
            Some(Client::Claude)
        );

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
        let home = make_temp_home("matrix");
        let ws = if cfg!(windows) {
            r"D:\work\my-project"
        } else {
            "/work/my-project"
        };

        let qoder_dir = resolve_memory_dir(&home, MemorySource::Qoder, ws);
        let claude_dir = resolve_memory_dir(&home, MemorySource::Claude, ws);
        let cb_dir = resolve_memory_dir(&home, MemorySource::CodeBuddy, ws);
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
        let agy_out = run_with_home(&agy_in, &home, Some(Client::Agy), None);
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

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn codebuddy_legacy_memories_dir_fallback_works() {
        let home = make_temp_home("cb-legacy");
        let ws = if cfg!(windows) {
            r"D:\work\legacy-proj"
        } else {
            "/work/legacy-proj"
        };
        let slug = to_codebuddy_slug(ws);
        let legacy_dir = home.join(".codebuddy").join("memories").join(&slug);
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(legacy_dir.join("MEMORY.md"), "- [L](l.md) — legacy cb\n").unwrap();

        let claude_in = json!({
            "hook_event_name": "SessionStart",
            "cwd": ws
        })
        .to_string();
        let out = run_with_home(&claude_in, &home, Some(Client::Claude), None);
        let ctx = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("legacy additionalContext");
        assert!(ctx.contains("legacy cb"));
        assert!(ctx.contains(&legacy_dir.to_string_lossy().into_owned()));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn msys_drive_path_normalizes_on_windows() {
        if cfg!(windows) {
            assert_eq!(
                normalize_workspace_path("/d/work/my-project"),
                r"D:\work\my-project"
            );
            assert_eq!(
                normalize_workspace_path("/d/work/my app/"),
                r"D:\work\my app"
            );
        }
    }
}
