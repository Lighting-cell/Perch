use crate::metrics::{AccountQuota, Balance, ContextUsage, MetricsSource};
use std::path::Path;
use std::time::SystemTime;

/// 只在 Qoder 的 /usage 页面可见时解析；不读取用户输入，不记录屏幕内容。
pub fn parse_qoder_usage(contents: &str) -> Option<AccountQuota> {
    let mut used = None;
    let mut limit = None;

    for line in contents.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("add-on credits used") {
            if let Some((entry_used, entry_limit)) = parse_fraction(line) {
                used = Some(entry_used);
                limit = Some(entry_limit);
                break;
            }
        }
        if lower.contains("plan credits used") && limit.is_none() {
            if let Some((entry_used, entry_limit)) = parse_fraction(line) {
                if entry_limit > 0 {
                    used = Some(entry_used);
                    limit = Some(entry_limit);
                }
            }
        }
    }

    let limit = limit?;
    if limit == 0 {
        return None;
    }
    let used = used.unwrap_or(0).min(limit);
    Some(AccountQuota {
        provider: "Qoder CN".to_string(),
        account: None,
        windows: Vec::new(),
        balance: Some(Balance {
            remaining: limit.saturating_sub(used) as f64,
            currency: "credits".to_string(),
            unlimited: false,
        }),
        updated_at: Some(SystemTime::now()),
        source: MetricsSource::Screen,
    })
}

pub fn parse_context_line(contents: &str) -> Option<ContextUsage> {
    for line in contents.lines().rev().take(12) {
        let lower = line.to_ascii_lowercase();
        let Some(context_at) = lower.find("context:") else {
            continue;
        };
        let tail = &line[context_at + "context:".len()..];
        let Some(open) = tail.find('(') else {
            continue;
        };
        let Some(close) = tail[open + 1..].find(')') else {
            continue;
        };
        let pair = &tail[open + 1..open + 1 + close];
        let Some((used, limit)) = pair.split_once('/') else {
            continue;
        };
        let Some(used) = parse_token_value(used) else {
            continue;
        };
        let Some(limit) = parse_token_value(limit) else {
            continue;
        };
        if limit > 0 {
            return Some(ContextUsage { used, limit });
        }
    }
    None
}

pub fn parse_codex_session_name(contents: &str, cwd: &Path) -> Option<String> {
    let cwd = cwd.to_string_lossy();
    let cwd_lower = cwd.to_ascii_lowercase();
    for line in contents.lines().rev().take(12) {
        let lower = line.to_ascii_lowercase();
        let Some(cwd_at) = lower.find(&cwd_lower) else {
            continue;
        };
        let tail = &line[cwd_at + cwd.len()..];
        let Some(separator) = tail.find('·') else {
            continue;
        };
        let name = tail[separator + '·'.len_utf8()..]
            .split("  ")
            .next()
            .unwrap_or("")
            .split("! warning")
            .next()
            .unwrap_or("")
            .trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

fn parse_token_value(value: &str) -> Option<u64> {
    let value = value.trim().to_ascii_lowercase();
    let multiplier = if value.ends_with('k') {
        1_000.0
    } else if value.ends_with('m') {
        1_000_000.0
    } else {
        1.0
    };
    let number: String = value
        .chars()
        .take_while(|character| character.is_ascii_digit() || *character == '.')
        .collect();
    let number = number.parse::<f64>().ok()?;
    Some((number * multiplier).round() as u64)
}

fn parse_fraction(line: &str) -> Option<(u64, u64)> {
    let token = line.split_whitespace().find(|token| token.contains('/'))?;
    let (used, limit) = token.split_once('/')?;
    let used = used
        .trim_matches(|character: char| !character.is_ascii_digit())
        .parse()
        .ok()?;
    let limit = limit
        .trim_matches(|character: char| !character.is_ascii_digit())
        .parse()
        .ok()?;
    Some((used, limit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_qoder_addon_credits() {
        let screen = r#"
 Qoder CLI CN ·  Usage   Status
  API quota and session token usage for the current conversation.
  QoderCN Plan              : Free
  Plan Expires At           : N/A
  Plan Credits Used         : 0/0
  Add-on Credits Used       : 58/200
  Org Resource Package      : N/A
"#;
        let quota = parse_qoder_usage(screen).unwrap();
        assert_eq!(quota.provider, "Qoder CN");
        let balance = quota.balance.unwrap();
        assert!((balance.remaining - 142.0).abs() < 0.01);
        assert_eq!(balance.currency, "credits");
    }

    #[test]
    fn ignores_zero_plan_credits() {
        let screen = "QoderCN Plan : Free\nPlan Credits Used : 0/0\n";
        assert!(parse_qoder_usage(screen).is_none());
    }

    #[test]
    fn parses_visible_context_footer() {
        let screen = "output\nMiniMax M4 thinking: medium D:\\demo\\projects\\Perch   context: 3% (22.1k/977k)\n";
        let context = parse_context_line(screen).unwrap();
        assert_eq!(context.used, 22_100);
        assert_eq!(context.limit, 977_000);
    }

    #[test]
    fn parses_codex_session_name_from_footer() {
        let screen = "conversation\nGPT-6.2-Sol medium D:\\demo\\projects\\Perch · 识别模型\n";
        let name =
            parse_codex_session_name(screen, Path::new("D:\\demo\\projects\\Perch")).unwrap();
        assert_eq!(name, "识别模型");
    }
}
