/// Detects whether a command string likely contains an embedded secret, token, or password.
///
/// Checks:
/// - Case-insensitive env assignments ending in `_TOKEN=`, `_SECRET=`, `_KEY=`, `_PASSWORD=`, `_PASSWD=`
///   (and bare `TOKEN=`, `SECRET=`, `PASSWORD=`, `PASSWD=`) with non-empty literal values
/// - `Authorization: Bearer ...`, `Bearer <token>`, `X-API-Key: <val>`, and `X-Auth-Token: <val>` headers
/// - Credential URLs (`scheme://user:pass@host`) with non-empty literal password
/// - PEM private key markers (`-----BEGIN ... PRIVATE KEY-----`)
/// - Known token prefixes (`ghp_`, `gho_`, `github_pat_`, `sk-`, `AKIA`, `glpat-`, `xoxb-`, `xoxp-`, `npm_`)
///   at token boundaries, plus realistic 3-segment `eyJ...` JWTs
/// - Inline `--password`, `--token`, `--secret` (space or `=`), `-p=`, and `curl -u`/`--user user:pass`
/// - `gesh_env set` commands passing a literal secret value for a sensitive variable name
pub fn contains_secret(cmd: &str) -> bool {
    if has_pem_private_key_marker(cmd) {
        return true;
    }

    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    if tokens.is_empty() {
        return false;
    }

    if scan_tokens_for_secret(&tokens) {
        return true;
    }

    for segment in split_command_segments(cmd) {
        if scan_tokens_for_secret(&segment) || segment_has_gesh_env_set_secret(&segment) {
            return true;
        }
    }

    false
}

fn scan_tokens_for_secret(tokens: &[&str]) -> bool {
    for (idx, &raw_tok) in tokens.iter().enumerate() {
        let tok = trim_quotes_and_delims(raw_tok);
        if tok.is_empty() {
            continue;
        }
        let next = tokens.get(idx + 1).copied();

        if has_secret_env_assignment(tok)
            || has_inline_secret_flag(tok, next)
            || has_user_pass_flag(tok, next)
            || is_bearer_secret(tok, next)
            || is_secret_header_token(tok, next)
            || has_credential_url(tok)
            || is_jwt_token(tok)
            || contains_known_token_prefix(raw_tok)
        {
            return true;
        }
    }

    false
}

fn trim_quotes_and_delims(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, '"' | '\'' | ';' | ',' | '(' | ')'))
}

fn unquote_value(s: &str) -> &str {
    let s = s.trim_matches(|c: char| matches!(c, ';' | ','));
    if s.len() >= 2 {
        let b = s.as_bytes();
        if (b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\'') {
            return &s[1..s.len() - 1];
        }
    }
    s.trim_matches(|c: char| matches!(c, '"' | '\''))
}

pub fn is_env_var_reference(val: &str) -> bool {
    if let Some(rest) = val.strip_prefix('$') {
        if rest.is_empty() {
            return false;
        }
        let inner = rest
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .unwrap_or(rest);
        return !inner.is_empty()
            && inner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    }
    false
}

fn has_pem_private_key_marker(cmd: &str) -> bool {
    let Some(start) = cmd.find("-----BEGIN ") else {
        return false;
    };
    cmd[start..].contains("PRIVATE KEY-----")
}

/// Keywords que marcam um nome de variável como portador de segredo, em qualquer
/// posição do nome e sem diferenciar maiúsculas (ex.: `MYTOKEN`, `gitlabToken`,
/// `APIcredential`). `_KEY` fica apenas como sufixo (junto de `KEY` exato e
/// variantes comuns sem `_`) para não mascarar nomes como `MONKEY` ou `KEYBOARD`.
const SECRET_NAME_KEYWORDS: [&str; 5] = ["TOKEN", "SECRET", "CREDENTIAL", "PASSWORD", "PASSWD"];

pub fn is_secret_name(name: &str) -> bool {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return false;
    }

    let upper = name.to_ascii_uppercase();
    upper == "KEY"
        || upper.ends_with("_KEY")
        || upper.ends_with("APIKEY")
        || upper.ends_with("PRIVATEKEY")
        || upper.ends_with("PRIVKEY")
        || upper.ends_with("SECRETKEY")
        || upper.ends_with("ACCESSKEY")
        || SECRET_NAME_KEYWORDS.iter().any(|kw| upper.contains(kw))
}

fn has_secret_env_assignment(tok: &str) -> bool {
    // CLI flags like `--api_key=foo` start with `-`; inline flags are handled separately.
    if tok.starts_with('-') {
        return false;
    }
    let Some((lhs, rhs)) = tok.split_once('=') else {
        return false;
    };
    let lhs = trim_quotes_and_delims(lhs);
    if !is_secret_name(lhs) {
        return false;
    }

    let val = unquote_value(rhs).trim();
    !val.is_empty() && !is_env_var_reference(val)
}

pub fn looks_like_credential_url(s: &str) -> bool {
    let Some((scheme, rest)) = s.split_once("://") else {
        return false;
    };
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let Some((creds, host)) = authority.rsplit_once('@') else {
        return false;
    };
    if host.is_empty() {
        return false;
    }
    let Some((user, pass)) = creds.split_once(':') else {
        return false;
    };
    let user = user.trim();
    let pass = pass.trim();
    !user.is_empty() && !pass.is_empty() && !is_env_var_reference(pass)
}

fn has_credential_url(tok: &str) -> bool {
    // Strip optional `KEY=` prefix if an env var holds a credential URL
    let candidate = match tok.split_once('=') {
        Some((_, rhs)) if rhs.contains("://") => unquote_value(rhs).trim(),
        _ => tok.trim(),
    };
    looks_like_credential_url(candidate)
}

fn has_user_pass_flag(tok: &str, next_raw: Option<&str>) -> bool {
    let val_opt = if let Some(rhs) = tok.strip_prefix("--user=") {
        Some(unquote_value(rhs))
    } else if tok == "-u" || tok == "--user" {
        next_raw.map(|n| unquote_value(trim_quotes_and_delims(n)))
    } else {
        None
    };

    let Some(val) = val_opt else {
        return false;
    };
    let Some((user, pass)) = val.split_once(':') else {
        return false;
    };
    let user = user.trim();
    let pass = pass.trim();
    !user.is_empty() && !pass.is_empty() && !is_env_var_reference(pass)
}

fn is_secret_header_token(tok: &str, next_raw: Option<&str>) -> bool {
    // Handle `-H'X-API-Key: secret'` / `-H"x-auth-token:secret"` without space after `-H`.
    let stripped = if let Some(rest) = tok.strip_prefix("-H") {
        let rest = rest.trim_start_matches(['\'', '"']);
        rest
    } else {
        tok
    };
    let lower = stripped.to_ascii_lowercase();
    for header in ["x-api-key:", "x-auth-token:"] {
        if let Some(after) = lower.strip_prefix(header) {
            if after.is_empty() {
                if let Some(next) = next_raw {
                    let val = unquote_value(trim_quotes_and_delims(next)).trim();
                    if !val.is_empty() && !is_env_var_reference(val) {
                        return true;
                    }
                }
            } else {
                let raw_after = &stripped[header.len()..];
                let val = unquote_value(raw_after).trim();
                if !val.is_empty() && !is_env_var_reference(val) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn looks_like_jwt(s: &str) -> bool {
    if !s.starts_with("eyJ") {
        return false;
    }
    let mut parts = s.split('.');
    let (Some(header), Some(payload), Some(sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };

    if header.len() < 10 || payload.len() < 10 || sig.len() < 8 {
        return false;
    }

    let is_b64url = |seg: &str| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
    };
    is_b64url(header) && is_b64url(payload) && is_b64url(sig)
}

fn is_jwt_token(tok: &str) -> bool {
    let candidate = match tok.split_once('=') {
        Some((_, rhs)) => unquote_value(trim_quotes_and_delims(rhs)),
        None => unquote_value(tok),
    }
    .trim();
    looks_like_jwt(candidate)
}

fn segment_has_gesh_env_set_secret(tokens: &[&str]) -> bool {
    // Skip any leading env assignments like `FOO=bar gesh_env set ...`.
    let mut idx = 0;
    while idx < tokens.len() {
        let t = trim_quotes_and_delims(tokens[idx]);
        if !t.starts_with('-') && t.contains('=') {
            idx += 1;
        } else {
            break;
        }
    }

    if idx + 1 >= tokens.len() {
        return false;
    }

    let cmd_name = trim_quotes_and_delims(tokens[idx]);
    if cmd_name.rsplit('/').next() != Some("gesh_env") {
        return false;
    }
    if trim_quotes_and_delims(tokens[idx + 1]) != "set" {
        return false;
    }

    let rest = &tokens[idx + 2..];
    let mut positional = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        let raw = rest[i];
        let t = trim_quotes_and_delims(raw);
        if matches!(t, "-p" | "--save" | "--profile") {
            i += 2;
            continue;
        }
        if t.starts_with("-p=") || t.starts_with("--save=") || t.starts_with("--profile=") {
            i += 1;
            continue;
        }
        if t == "--" {
            positional.extend_from_slice(&rest[i + 1..]);
            break;
        }
        if t.starts_with('-') {
            i += 1;
            continue;
        }
        positional.push(raw);
        i += 1;
    }

    if positional.len() < 2 {
        return false;
    }

    let key = trim_quotes_and_delims(positional[0]);
    if key.contains('=') || !is_secret_name(key) {
        return false;
    }

    let val = unquote_value(trim_quotes_and_delims(positional[1])).trim();
    !val.is_empty() && !is_env_var_reference(val)
}

fn split_command_segments(cmd: &str) -> Vec<Vec<&str>> {
    let bytes = cmd.as_bytes();
    let mut segments = Vec::new();
    let mut cur_segment = Vec::new();
    let mut tok_start: Option<usize> = None;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if let Some(q) = quote {
            if b == b'\\' && q == b'"' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }

        if b == b'\\' {
            tok_start.get_or_insert(i);
            escaped = true;
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' {
            tok_start.get_or_insert(i);
            quote = Some(b);
            i += 1;
            continue;
        }

        let sep_len = if b == b';' {
            1
        } else if b == b'&' && bytes.get(i + 1) == Some(&b'&') {
            2
        } else if b == b'|' {
            if bytes.get(i + 1) == Some(&b'|') {
                2
            } else {
                1
            }
        } else {
            0
        };

        if sep_len > 0 {
            if let Some(start) = tok_start.take() {
                cur_segment.push(&cmd[start..i]);
            }
            if !cur_segment.is_empty() {
                segments.push(std::mem::take(&mut cur_segment));
            }
            i += sep_len;
            continue;
        }

        if b.is_ascii_whitespace() {
            if let Some(start) = tok_start.take() {
                cur_segment.push(&cmd[start..i]);
            }
        } else {
            tok_start.get_or_insert(i);
        }
        i += 1;
    }

    if let Some(start) = tok_start {
        cur_segment.push(&cmd[start..]);
    }
    if !cur_segment.is_empty() {
        segments.push(cur_segment);
    }

    segments
}

fn has_inline_secret_flag(tok: &str, next_raw: Option<&str>) -> bool {
    // Handle long flags such as `--api-key=xyz`, `--auth-token xyz`, `--client-secret=xyz`, etc.
    if let Some(rest) = tok.strip_prefix("--") {
        let (flag_name, eq_rhs) = match rest.split_once('=') {
            Some((name, rhs)) => (name, Some(rhs)),
            None => (rest, None),
        };
        let normalized_name = flag_name.replace('-', "_");
        if is_secret_name(&normalized_name) {
            if let Some(rhs) = eq_rhs {
                let val = unquote_value(rhs).trim();
                return !val.is_empty() && !is_env_var_reference(val);
            }
            if let Some(next) = next_raw {
                let next_val = unquote_value(trim_quotes_and_delims(next)).trim();
                if !next_val.is_empty()
                    && !next_val.starts_with('-')
                    && !matches!(next_val, ";" | "&&" | "||" | "|")
                    && !is_env_var_reference(next_val)
                {
                    return true;
                }
            }
        }
    }

    // Short flag `-p=<secret>` (distinct from `-p <pkg>` used by `cargo`/`mkdir`).
    if let Some(rhs) = tok.strip_prefix("-p=").or_else(|| tok.strip_prefix("-P=")) {
        let val = unquote_value(rhs).trim();
        return !val.is_empty() && !is_env_var_reference(val);
    }

    false
}

fn is_bearer_secret(tok: &str, next_raw: Option<&str>) -> bool {
    if !(tok.eq_ignore_ascii_case("bearer") || tok.to_ascii_lowercase().ends_with(":bearer")) {
        return false;
    }
    let Some(next) = next_raw else {
        return false;
    };
    let val = unquote_value(trim_quotes_and_delims(next)).trim();
    !val.is_empty() && !val.starts_with('-') && !is_env_var_reference(val)
}

fn contains_known_token_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let prefixes: [(&[u8], usize, bool); 14] = [
        (b"ghp_", 4, false),
        (b"gho_", 4, false),
        (b"ghu_", 4, false),
        (b"ghs_", 4, false),
        (b"ghr_", 4, false),
        (b"github_pat_", 4, false),
        (b"sk-", 4, false),
        (b"AKIA", 8, true),
        (b"glpat-", 4, false),
        (b"xoxb-", 4, false),
        (b"xoxp-", 4, false),
        (b"npm_", 4, false),
        (b"hf_", 4, false),
        (b"pypi-", 4, false),
    ];

    for (prefix, min_payload, require_upper_alnum) in prefixes {
        let mut search_from = 0;
        while let Some(rel_idx) = find_subslice(&bytes[search_from..], prefix) {
            let idx = search_from + rel_idx;
            let boundary_ok = if idx == 0 {
                true
            } else {
                let prev = bytes[idx - 1];
                !prev.is_ascii_alphanumeric() && prev != b'_' && prev != b'-'
            };

            if boundary_ok {
                let rest = &bytes[idx + prefix.len()..];
                let payload_len = rest
                    .iter()
                    .take_while(|&&b| {
                        if require_upper_alnum {
                            b.is_ascii_uppercase() || b.is_ascii_digit()
                        } else {
                            b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
                        }
                    })
                    .count();
                if payload_len >= min_payload {
                    return true;
                }
            }

            search_from = idx + 1;
        }
    }

    false
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_env_assignments_case_insensitively() {
        assert!(contains_secret("GITHUB_TOKEN=ghp_123456 cargo publish"));
        assert!(contains_secret("export api_secret='s3cr3t'"));
        assert!(contains_secret("aws_access_key=\"xyz123\" ./deploy.sh"));
        assert!(contains_secret("DB_PASSWORD=hunter2 psql"));
        assert!(contains_secret("db_passwd=hunter2 psql"));
        assert!(!contains_secret(
            "GITHUB_TOKEN=$MY_ENV_TOKEN gh auth status"
        ));
        assert!(!contains_secret("FOO_KEY= ./script.sh"));
    }

    #[test]
    fn detects_bearer_and_token_prefixes_without_false_positives() {
        assert!(contains_secret(
            "curl -H 'Authorization: Bearer eyJhbGciOiJIUzI1NiJ9' https://api.example.com"
        ));
        assert!(contains_secret("echo ghp_abcdef123456"));
        assert!(contains_secret("echo gho_abcdef123456"));
        assert!(contains_secret("echo github_pat_11ABCDEF123"));
        assert!(contains_secret("OPENAI_KEY=sk-proj12345678 python app.py"));
        assert!(contains_secret("echo sk-abc12345"));
        assert!(contains_secret("export ID=AKIAIOSFODNN7EXAMPLE"));
        assert!(contains_secret(
            "git clone https://oauth2:glpat-abc12345@gitlab.com/org/repo.git"
        ));
        assert!(contains_secret("echo xoxb-1234-5678-abcd"));
        assert!(contains_secret("echo xoxp-1234-5678-abcd"));
        assert!(contains_secret("echo npm_AbCdEf123456"));

        // Non-secrets containing `sk-` / `npm_` mid-word or common commands must pass
        assert!(!contains_secret("docker build -t flask-app ."));
        assert!(!contains_secret("cargo test -p gesh-engine"));
        assert!(!contains_secret("mkdir -p src/task-1"));
        assert!(!contains_secret("git commit -m 'update password docs'"));
        assert!(!contains_secret("echo my_npm_cache_dir"));
    }

    #[test]
    fn detects_inline_cli_flags_with_values() {
        assert!(contains_secret("mysql -u root --password=mysecret"));
        assert!(contains_secret("mysql -u root --password mysecret"));
        assert!(contains_secret("gh api --token=abc123"));
        assert!(contains_secret("tool --secret topsecret"));
        assert!(contains_secret("mysql -u root -p=hunter2"));
        assert!(!contains_secret("psql -U postgres --password"));
        assert!(!contains_secret("cargo build -p gesh"));
    }

    #[test]
    fn detects_gesh_env_set_literal_secrets_and_allows_safe_invocations() {
        assert!(!contains_secret("gesh_env set OPENAI_API_KEY"));
        assert!(!contains_secret("gesh_env set -p staging OPENAI_API_KEY"));
        assert!(!contains_secret("gesh_env set OPENAI_API_KEY -p staging"));
        assert!(!contains_secret("gesh_env set API_URL https://example.com"));
        assert!(!contains_secret("gesh_env set OPENAI_API_KEY $MY_KEY"));
        assert!(!contains_secret(
            "gesh_env set OPENAI_API_KEY \"${MY_KEY}\""
        ));
        assert!(!contains_secret("gesh_env set OPENAI_API_KEY \"\""));
        assert!(!contains_secret("gesh_env load .env"));
        assert!(!contains_secret("load_env .env.staging"));
        assert!(!contains_secret("gesh_env use staging"));
        assert!(!contains_secret("gesh_env paste"));
        assert!(!contains_secret("gesh_env set OPENAI_API_KEY && echo ok"));

        assert!(contains_secret(
            "gesh_env set OPENAI_API_KEY my_super_secret_123"
        ));
        assert!(contains_secret(
            "gesh_env set -p staging DB_PASSWORD hunter2"
        ));
        assert!(contains_secret(
            "gesh_env set --save=work AUTH_TOKEN xyz789"
        ));
        assert!(contains_secret(
            "gesh_env set --save work auth_token \"my secret\""
        ));
        assert!(contains_secret(
            "gesh_env set OPENAI_API_KEY my_secret -p staging"
        ));
        assert!(contains_secret("gesh_env set MY_SECRET=rawvalue"));
        assert!(contains_secret(
            "echo ok && gesh_env set -p prod API_KEY secret123"
        ));
        assert!(contains_secret(
            "echo ok;gesh_env set DB_PASSWD hunter2|cat"
        ));
    }

    #[test]
    fn detects_credential_urls_pem_jwts_curl_user_and_api_headers() {
        // Credential URLs
        assert!(contains_secret(
            "psql postgres://admin:hunter2@db.example.com:5432/app"
        ));
        assert!(contains_secret(
            "redis-cli -u redis://default:s3cr3t@127.0.0.1:6379"
        ));
        assert!(!contains_secret(
            "git clone https://git@github.com/org/repo.git"
        ));
        assert!(!contains_secret("curl https://api.example.com/v1/status"));
        assert!(!contains_secret(
            "psql postgres://admin:$PGPASS@localhost/db"
        ));
        assert!(!contains_secret(
            "psql postgres://admin:${PGPASS}@localhost/db"
        ));

        // PEM private key markers
        assert!(contains_secret(
            "echo '-----BEGIN RSA PRIVATE KEY-----\nMIIE...'"
        ));
        assert!(contains_secret(
            "printf '-----BEGIN OPENSSH PRIVATE KEY-----'"
        ));
        assert!(!contains_secret("cat -----BEGIN CERTIFICATE-----"));

        // JWTs
        assert!(contains_secret(
            "echo eyJhbGciOiJIUzI1NiJ9.eyJ1c2VyIjoiYWxpY2UifQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
        ));
        assert!(!contains_secret("echo eyJ.a.b"));
        assert!(!contains_secret("echo eyJfoo.bar.baz"));

        // curl -u / --user
        assert!(contains_secret(
            "curl -u alice:s3cr3t https://api.example.com"
        ));
        assert!(contains_secret(
            "curl --user alice:s3cr3t https://api.example.com"
        ));
        assert!(contains_secret(
            "curl --user=alice:s3cr3t https://api.example.com"
        ));
        assert!(!contains_secret("curl -u myuser https://api.example.com"));
        assert!(!contains_secret(
            "curl -u alice:$MY_PASS https://api.example.com"
        ));
        assert!(!contains_secret("mysql -u root"));

        // X-API-Key / X-Auth-Token headers
        assert!(contains_secret(
            "curl -H 'X-API-Key: my_secret_val' https://api.example.com"
        ));
        assert!(contains_secret(
            "curl -H 'x-auth-token:abc123' https://api.example.com"
        ));
        assert!(!contains_secret(
            "curl -H 'X-API-Key: $API_KEY' https://api.example.com"
        ));
    }

    #[test]
    fn detects_quoted_leading_whitespace_secrets_and_compact_bearer_header() {
        // Quoted env assignments with leading whitespace
        assert!(contains_secret("export DB_PASSWORD=\"   secret\""));
        assert!(contains_secret("export DB_PASSWORD='   secret'"));
        assert!(contains_secret("DB_PASSWORD=\"   secret\"; echo ok"));
        assert!(!contains_secret("export DB_PASSWORD=\"   \""));
        assert!(!contains_secret("export DB_PASSWORD=\"   $MY_PASS\""));

        // gesh_env set with leading whitespace in quoted values
        assert!(contains_secret("gesh_env set MY_SECRET=\" secret\""));
        assert!(contains_secret("gesh_env set MY_SECRET='   secret'"));
        assert!(contains_secret("gesh_env set MY_SECRET \"   secret\""));
        assert!(contains_secret("gesh_env set -p prod API_KEY \"  tok123\""));
        assert!(!contains_secret("gesh_env set MY_SECRET \"   \""));
        assert!(!contains_secret("gesh_env set MY_SECRET \"  $MY_VAR\""));

        // Authorization:Bearer without space after colon
        assert!(contains_secret(
            "curl -H 'Authorization:Bearer my_token_123' https://api.example.com"
        ));
        assert!(contains_secret(
            "curl -H \"authorization:bearer tok_xyz\" https://api.example.com"
        ));
        assert!(!contains_secret(
            "curl -H 'Authorization:Bearer $TOKEN' https://api.example.com"
        ));
        assert!(!contains_secret(
            "curl -H 'Authorization:Bearer' -X GET https://api.example.com"
        ));
    }

    #[test]
    fn expanded_secret_names_flags_headers_and_prefixes() {
        assert!(contains_secret("MYTOKEN=abc123"));
        assert!(contains_secret("APIcredential=xyz"));
        assert!(contains_secret("gitlabToken=abc"));
        assert!(contains_secret("mycredential=hunter2"));
        assert!(contains_secret("APIKEY=xyz"));
        assert!(contains_secret("KEY=xyz"));
        assert!(contains_secret("cli --api-key=xyz"));
        assert!(contains_secret("cli --auth-token mytok123"));
        assert!(contains_secret("cli --client-secret=abc"));
        assert!(contains_secret(
            "curl -H'X-API-Key: secret123' https://api.example.com"
        ));
        assert!(contains_secret("export T=ghs_1234567890"));
        assert!(contains_secret("export T=hf_1234567890"));
        assert!(contains_secret("export T=pypi-1234567890"));

        assert!(!contains_secret("echo \"my token is x\""));
        assert!(!contains_secret("rg credential docs/"));
        assert!(!contains_secret("MONKEY=1"));
        assert!(!contains_secret("KEYBOARD=us"));
    }
}
