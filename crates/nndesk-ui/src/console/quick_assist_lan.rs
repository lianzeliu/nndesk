//! 分享口令智能解析与多字节安全的票据/PIN/自定义 ID 格式化辅助函数。
//! 局域网 mDNS 发现卡片已移除：所有连接经自建服务器协调。
//!
//! @author kongweiguang

/// 智能解析粘贴的远程协助文本（支持 `nnd1:...` 票据、EndpointId 或带验证码的完整分享口令）。
///
/// 全程基于字符边界与子串定位，安全处理中英文标点与多字节 UTF-8，绝不触发字节切片 panic。
pub fn parse_assist_share_input(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }

    if let Some(start) = trimmed.find("nnd1:") {
        let rest = &trimmed[start..];
        let ticket_len = rest
            .char_indices()
            .take_while(|(_, ch)| is_ticket_char(*ch))
            .last()
            .map(|(idx, ch)| idx + ch.len_utf8())
            .unwrap_or(0);
        if ticket_len > "nnd1:".len() {
            let ticket = rest[..ticket_len].to_owned();
            let surrounding = format!("{} {}", &trimmed[..start], &rest[ticket_len..]);
            let pin = extract_pin_from_text(&surrounding);
            return (ticket, pin);
        }
    }

    if let Some(pin_code) = extract_pin_from_text(trimmed)
        && let Some(target) = extract_target_without_pin(trimmed)
    {
        return (target, Some(pin_code));
    }

    (trimmed.to_owned(), None)
}

/// 判断输入是否为自定义 ID（alias）：1-20 位字母数字与 `-`/`_`、首位非 0，
/// 且不是 `nnd1:` 票据或约 52 位裸 EndpointId。纯 6 位数字也算 alias 候选（单 token 时优先解析）。
pub fn is_custom_alias_like(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("nnd1:") || trimmed.len() > 20 {
        return false;
    }
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() && first != '0' => {}
        _ => return false,
    }
    trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

/// 判断字符是否属于 `nnd1:...` 分享票据有效载荷字符集。
fn is_ticket_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, ':' | '-' | '_' | '.' | '+' | '/' | '=')
}

/// 从分享口令辅助文本中提取 6 位数字验证码（优先匹配带中文/英文标签字段，其次匹配分组 `NNN NNN` 或 6 位独立数字）。
fn extract_pin_from_text(text: &str) -> Option<String> {
    for label in ["验证码", "PIN", "pin", "Pin", "口令", "密码"] {
        if let Some(pos) = text.find(label) {
            let tail = &text[pos + label.len()..];
            let mut digits = String::with_capacity(6);
            let mut started = false;
            for ch in tail.chars() {
                if ch.is_ascii_digit() {
                    started = true;
                    digits.push(ch);
                    if digits.len() == 6 {
                        return Some(digits);
                    }
                } else if (!started && (ch.is_whitespace() || matches!(ch, ':' | '：' | '=' | '-')))
                    || (started && (ch == ' ' || ch == '-'))
                {
                    continue;
                } else {
                    break;
                }
            }
        }
    }

    let tokens: Vec<&str> = text
        .split(|ch: char| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    ':' | '：' | ',' | '，' | ';' | '；' | '(' | ')' | '（' | '）'
                )
        })
        .filter(|tok| !tok.is_empty())
        .collect();

    for pair in tokens.windows(2) {
        if pair[0].len() == 3
            && pair[1].len() == 3
            && pair[0].chars().all(|ch| ch.is_ascii_digit())
            && pair[1].chars().all(|ch| ch.is_ascii_digit())
        {
            return Some(format!("{}{}", pair[0], pair[1]));
        }
    }

    tokens
        .into_iter()
        .find(|tok| tok.len() == 6 && tok.chars().all(|ch| ch.is_ascii_digit()))
        .map(str::to_owned)
}

/// 在不含 `nnd1:` 前缀的多字段分享文本中提取目标 EndpointId / 节点标识。
fn extract_target_without_pin(text: &str) -> Option<String> {
    text.split(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                ':' | '：' | ',' | '，' | ';' | '；' | '(' | ')' | '（' | '）'
            )
    })
    .find(|tok| {
        (tok.len() >= 10
            && tok
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
            && tok.chars().any(|ch| ch.is_ascii_digit()))
            || (is_custom_alias_like(tok)
                && !tok.eq_ignore_ascii_case("pin")
                && !(tok.len() == 6 && tok.chars().all(|ch| ch.is_ascii_digit())))
    })
    .map(str::to_owned)
}

/// 将 6 位字符临时 PIN 格式化为易读的 `XXX XXX` 分组形式，按 Unicode 字符边界切分避免多字节输入 panic。
pub fn format_pin(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().filter(|ch| !ch.is_whitespace()).collect();
    if chars.len() == 6 {
        let left: String = chars[..3].iter().collect();
        let right: String = chars[3..].iter().collect();
        format!("{left} {right}")
    } else {
        chars.into_iter().collect()
    }
}

/// 从局域网发现的直连地址列表中优先提取 RFC1918 私网 IPv4 或链路本地地址用于界面展示，
/// 避免将外部公网 QAD 反射地址误显示在「局域网附近设备」卡片中。
pub fn preferred_lan_address_label(addresses: &[String]) -> String {
    fn strip_port(raw: &str) -> &str {
        if let Some(rest) = raw.strip_prefix('[')
            && let Some((host, _)) = rest.split_once(']')
        {
            return host;
        }
        raw.rsplit_once(':')
            .and_then(|(host, port)| {
                (!host.contains(':') && port.chars().all(|c| c.is_ascii_digit())).then_some(host)
            })
            .unwrap_or(raw)
    }
    let is_private_lan = |addr: &str| -> bool {
        let host = strip_port(addr.trim());
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            return match ip {
                std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
                std::net::IpAddr::V6(v6) => {
                    let seg0 = v6.segments()[0];
                    (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
                }
            };
        }
        false
    };
    addresses
        .iter()
        .find(|addr| is_private_lan(addr))
        .map(|addr| strip_port(addr.trim()).to_owned())
        .unwrap_or_else(|| "同网段直连".to_owned())
}

/// 压缩过长的分享票据或节点标识以便展示，按 Unicode 字符数切分防止多字节 UTF-8 越界 panic；复制操作仍复制完整字符串。
pub fn compact_ticket(ticket: &str) -> String {
    let chars: Vec<char> = ticket.chars().collect();
    if chars.len() <= 24 {
        ticket.to_owned()
    } else {
        let head: String = chars[..12].iter().collect();
        let tail: String = chars[chars.len() - 6..].iter().collect();
        format!("{head}…{tail}")
    }
}
