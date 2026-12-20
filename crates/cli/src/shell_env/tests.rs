use super::cli_env::run_env_cli_with;
use super::*;
use crate::cli_io::{write_to_safe, Out};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use tempfile::TempDir;

#[test]
fn path_add_dedup_order_move_and_rm() {
    let mut store = PathStore::default();
    let initial = vec!["/usr/bin".to_string(), "/bin".to_string()];

    // Prepend /opt/a e depois /opt/b -> /opt/b fica na frente de /opt/a
    let r1 = apply_path_add(
        &mut store,
        &initial,
        &["/opt/a".to_string()],
        AddPathOptions::default(),
    );
    assert!(r1.path_changed && r1.store_changed);
    assert_eq!(r1.new_path_entries, vec!["/opt/a", "/usr/bin", "/bin"]);
    assert_eq!(store.prepend, vec!["/opt/a"]);

    let r2 = apply_path_add(
        &mut store,
        &r1.new_path_entries,
        &["/opt/b".to_string()],
        AddPathOptions::default(),
    );
    assert_eq!(
        r2.new_path_entries,
        vec!["/opt/b", "/opt/a", "/usr/bin", "/bin"]
    );
    assert_eq!(store.prepend, vec!["/opt/b", "/opt/a"]);

    // Re-adicionar sem -m não duplica nem move
    let r3 = apply_path_add(
        &mut store,
        &r2.new_path_entries,
        &["/opt/a".to_string()],
        AddPathOptions::default(),
    );
    assert!(!r3.path_changed && !r3.store_changed);
    assert_eq!(r3.skipped_existing, vec!["/opt/a"]);
    assert_eq!(
        r3.new_path_entries,
        vec!["/opt/b", "/opt/a", "/usr/bin", "/bin"]
    );

    // -m reposiciona para o início; -a -m move para o fim (append)
    let r4 = apply_path_add(
        &mut store,
        &r3.new_path_entries,
        &["/opt/a".to_string()],
        AddPathOptions {
            move_existing: true,
            ..Default::default()
        },
    );
    assert_eq!(
        r4.new_path_entries,
        vec!["/opt/a", "/opt/b", "/usr/bin", "/bin"]
    );
    assert_eq!(store.prepend, vec!["/opt/a", "/opt/b"]);

    let r5 = apply_path_add(
        &mut store,
        &r4.new_path_entries,
        &["/opt/a".to_string()],
        AddPathOptions {
            append: true,
            move_existing: true,
            ..Default::default()
        },
    );
    assert_eq!(
        r5.new_path_entries,
        vec!["/opt/b", "/usr/bin", "/bin", "/opt/a"]
    );
    assert_eq!(store.prepend, vec!["/opt/b"]);
    assert_eq!(store.append, vec!["/opt/a"]);

    // --session não altera store
    let r6 = apply_path_add(
        &mut store,
        &r5.new_path_entries,
        &["/tmp/sess".to_string()],
        AddPathOptions {
            session_only: true,
            ..Default::default()
        },
    );
    assert!(r6.path_changed);
    assert!(!r6.store_changed);
    assert_eq!(
        r6.new_path_entries,
        vec!["/tmp/sess", "/opt/b", "/usr/bin", "/bin", "/opt/a"]
    );
    assert_eq!(store.prepend, vec!["/opt/b"]);
    assert_eq!(store.append, vec!["/opt/a"]);

    // merge_paths preserva prepend[0] primeiro, sessão no meio, append no fim, sem duplicatas
    let merged = merge_paths(
        &store,
        &[
            "/usr/bin".to_string(),
            "/opt/a".to_string(),
            "/bin".to_string(),
            "/usr/bin".to_string(),
        ],
    );
    assert_eq!(merged, vec!["/opt/b", "/usr/bin", "/bin", "/opt/a"]);

    // rm remove tanto da sessão quanto de paths.toml
    let r7 = apply_path_rm(
        &mut store,
        &r6.new_path_entries,
        &[vec!["/opt/b".to_string()], vec!["/opt/a".to_string()]],
    );
    assert!(r7.path_changed && r7.store_changed);
    assert_eq!(r7.new_path_entries, vec!["/tmp/sess", "/usr/bin", "/bin"]);
    assert!(store.prepend.is_empty());
    assert!(store.append.is_empty());
}

#[test]
fn path_resolution_tilde_relative_force_and_nul_rejection() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let work = home.join("work");
    let existing = work.join("bin");
    fs::create_dir_all(&existing).unwrap();

    let home_str = home.to_string_lossy().into_owned();
    let work_str = work.to_string_lossy().into_owned();

    // Tilde + relativo contra $PWD
    let r_tilde = resolve_dir_path("~/work/bin", "/somewhere", &home_str, false).unwrap();
    assert_eq!(Path::new(&r_tilde), fs::canonicalize(&existing).unwrap());

    let r_rel = resolve_dir_path("./bin", &work_str, &home_str, false).unwrap();
    assert_eq!(Path::new(&r_rel), fs::canonicalize(&existing).unwrap());

    // Inexistente falha sem --force e normaliza lexicalmente com --force
    assert!(resolve_dir_path("./missing/../ghost", &work_str, &home_str, false).is_err());
    let r_forced = resolve_dir_path("./missing/../ghost", &work_str, &home_str, true).unwrap();
    assert_eq!(r_forced, format!("{work_str}/ghost"));

    // Arquivo comum é rejeitado mesmo com --force
    let regular_file = work.join("file.txt");
    fs::write(&regular_file, b"hi").unwrap();
    assert!(resolve_dir_path("file.txt", &work_str, &home_str, true).is_err());

    // Byte NUL rejeitado
    assert!(resolve_dir_path("bin\0evil", &work_str, &home_str, true).is_err());
}

#[test]
fn path_store_atomic_roundtrip_and_osc_sanitization() {
    let tmp = TempDir::new().unwrap();
    let toml_path = tmp.path().join("gesh").join("paths.toml");
    let store = PathStore {
        prepend: vec!["/home/u/.local/bin".to_string(), "/opt/tools".to_string()],
        append: vec!["/opt/legacy".to_string()],
    };
    save_path_store(&toml_path, &store).unwrap();
    let loaded = load_path_store(&toml_path).unwrap();
    assert_eq!(loaded, store);

    // Quote POSIX sem OSC 1337 redundante (init.bash emite gesh_path autenticado após eval)
    let shell_out = format_path_shell_commands(&[
        "/dir with 'quote'".to_string(),
        "/bad\x07\x1b\r\npath".to_string(),
    ]);
    assert_eq!(
        shell_out,
        "export PATH='/dir with '\\''quote'\\'':/bad\x07\x1b\r\npath'\n"
    );
    assert!(!shell_out.contains("1337;gesh_path"));
}

#[test]
fn parse_dotenv_handles_quotes_comments_crlf_and_blocks_shell_injection() {
    let tmp = TempDir::new().unwrap();
    let pwn_marker = tmp.path().join("pwned");
    let input = format!(
        "\u{feff}# Comentário inicial\r\n\
         \r\n\
         export SIMPLE=hello_world\r\n\
         TRIMMED =  spaced value   # comentário inline\r\n\
         HASH_INSIDE=foo#bar\r\n\
         WITH_EQ=postgres://user:pass@localhost:5432/db?sslmode=require\r\n\
         SINGLE='literal\\n$(touch {})#not_comment'\r\n\
         DOUBLE=\"line1\\nline2\\t\\\"quoted\\\"\\\\end\" # trailing\r\n\
         UNQUOTED_CMD=$(touch {})\r\n\
         BACKTICK=`touch {}`\r\n",
        pwn_marker.display(),
        pwn_marker.display(),
        pwn_marker.display(),
    );

    let parsed = parse_dotenv(&input).unwrap();
    assert!(
        !pwn_marker.exists(),
        "parse_dotenv não pode executar shell!"
    );

    let map: HashMap<_, _> = parsed.iter().cloned().collect();
    assert_eq!(map["SIMPLE"], "hello_world");
    assert_eq!(map["TRIMMED"], "spaced value");
    assert_eq!(map["HASH_INSIDE"], "foo#bar");
    assert_eq!(
        map["WITH_EQ"],
        "postgres://user:pass@localhost:5432/db?sslmode=require"
    );
    assert_eq!(
        map["SINGLE"],
        format!("literal\\n$(touch {})#not_comment", pwn_marker.display())
    );
    assert_eq!(map["DOUBLE"], "line1\nline2\t\"quoted\"\\end");
    assert_eq!(
        map["UNQUOTED_CMD"],
        format!("$(touch {})", pwn_marker.display())
    );
    assert_eq!(map["BACKTICK"], format!("`touch {}`", pwn_marker.display()));

    // Nomes inválidos são rejeitados
    assert!(parse_dotenv("123BAD=1").is_err());
    assert!(parse_dotenv("BAD-NAME=1").is_err());
    assert!(parse_dotenv("NO_EQUALS").is_err());
    assert!(parse_dotenv("UNCLOSED=\"abc").is_err());
    assert!(parse_dotenv("UNCLOSED='abc").is_err());

    // Roundtrip de serialização preserva caracteres especiais
    let serialized = serialize_dotenv(&parsed).unwrap();
    let reparsed = parse_dotenv(&serialized).unwrap();
    assert_eq!(reparsed, parsed);

    // Saída Bash usa __gesh_env_apply_kv com single-quotes POSIX
    let bash = format_env_shell_commands(&[("A".into(), "x'$(id)".into())]).unwrap();
    assert_eq!(bash, "__gesh_env_apply_kv 'A' 'x'\\''$(id)'\n");
}

#[test]
fn profile_validation_rejects_traversal_and_sets_strict_unix_perms() {
    for bad in [
        "",
        ".",
        "..",
        "a..b",
        "../evil",
        "foo/bar",
        "foo\\bar",
        ".hidden",
        "-dash",
        "bad name",
        "bad\0name",
    ] {
        assert!(
            validate_profile_name(bad).is_err(),
            "Perfil '{bad}' deveria ser rejeitado"
        );
    }

    for good in ["dev", "prod-1", "staging_us.east"] {
        assert!(validate_profile_name(good).is_ok());
    }

    let tmp = TempDir::new().unwrap();
    let envs_dir = tmp.path().join("envs");
    let entries = vec![
        (
            "OPENAI_API_KEY".to_string(),
            "sk-proj1234567890abcd".to_string(),
        ),
        ("APP_ENV".to_string(), "prod".to_string()),
    ];

    let saved_path = save_env_profile(&envs_dir, "prod", &entries, false).unwrap();
    assert_eq!(saved_path, envs_dir.join("prod.env"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = fs::metadata(&envs_dir).unwrap().permissions().mode() & 0o777;
        let file_mode = fs::metadata(&saved_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "envs/ deve ter permissão 0700");
        assert_eq!(file_mode, 0o600, "perfil .env deve ter permissão 0600");
    }

    let loaded = load_env_profile(&envs_dir, "prod").unwrap();
    assert_eq!(loaded, entries);
    assert_eq!(list_env_profiles(&envs_dir).unwrap(), vec!["prod"]);

    // Merge preserva chaves anteriores e atualiza existentes
    let updated_path = save_env_profile(
        &envs_dir,
        "prod",
        &[
            ("APP_ENV".to_string(), "staging".to_string()),
            ("PORT".to_string(), "8080".to_string()),
        ],
        true,
    )
    .unwrap();
    assert_eq!(updated_path, saved_path);
    let reloaded = load_env_profile(&envs_dir, "prod").unwrap();
    assert_eq!(
        reloaded,
        vec![
            (
                "OPENAI_API_KEY".to_string(),
                "sk-proj1234567890abcd".to_string()
            ),
            ("APP_ENV".to_string(), "staging".to_string()),
            ("PORT".to_string(), "8080".to_string()),
        ]
    );

    remove_env_profile(&envs_dir, "prod").unwrap();
    assert!(list_env_profiles(&envs_dir).unwrap().is_empty());
}

#[test]
fn from_nul_and_secret_masking() {
    let nul_bytes = b"API_KEY\0sk-proj-secret8f2a\0EMPTY\0\0MULTI\0line1\nline2\0APP_NAME\0gesh\0";
    let pairs = parse_nul_pairs(nul_bytes).unwrap();
    assert_eq!(
        pairs,
        vec![
            ("API_KEY".to_string(), "sk-proj-secret8f2a".to_string()),
            ("EMPTY".to_string(), String::new()),
            ("MULTI".to_string(), "line1\nline2".to_string()),
            ("APP_NAME".to_string(), "gesh".to_string()),
        ]
    );

    assert!(parse_nul_pairs(b"KEY_ONLY").is_err());
    assert!(parse_nul_pairs(b"KEY\0UNTERM").is_err());
    assert!(parse_nul_pairs(b"BAD-KEY\0val\0").is_err());

    // Mascaramento
    assert_eq!(mask_value("sk-proj-secret8f2a"), "sk-p***8f2a");
    assert_eq!(mask_value("short123"), "***");
    assert_eq!(mask_value("123456789"), "***");

    assert!(is_sensitive_env("OPENAI_API_KEY", "anything"));
    assert!(is_sensitive_env("TOKEN", "abc"));
    assert!(is_sensitive_env("MY_VAR", "ghp_1234567890"));
    assert!(is_sensitive_env("CUSTOM", "Bearer xyz123456789"));
    assert!(!is_sensitive_env("APP_NAME", "gesh"));

    let masked = format_env_status(&pairs, false);
    assert!(masked.contains("API_KEY=sk-p***8f2a"));
    assert!(masked.contains("APP_NAME=gesh"));
    assert!(masked.contains("--reveal"));

    let revealed = format_env_status(&pairs, true);
    assert!(revealed.contains("API_KEY=sk-proj-secret8f2a"));
    assert!(!revealed.contains("--reveal"));
}

#[test]
fn mask_value_masks_short_secrets_entirely() {
    assert_eq!(mask_value(""), "***");
    assert_eq!(mask_value("hunter2"), "***");
    assert_eq!(mask_value("12345678901"), "***");
    assert_eq!(mask_value("123456789012"), "1234***9012");
}

#[cfg(unix)]
#[test]
fn load_env_profile_refuses_symlink_and_non_regular_files() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let envs_dir = tmp.path().join("envs");
    save_env_profile(
        &envs_dir,
        "ok",
        &[("APP_MODE".to_string(), "dev".to_string())],
        false,
    )
    .unwrap();
    let loaded = load_env_profile(&envs_dir, "ok").unwrap();
    assert_eq!(loaded, vec![("APP_MODE".to_string(), "dev".to_string())]);

    let outside = tmp.path().join("outside.env");
    fs::write(&outside, "SECRET_VAL=123\n").unwrap();
    symlink(&outside, envs_dir.join("sym.env")).unwrap();
    assert!(load_env_profile(&envs_dir, "sym").is_err());

    fs::create_dir_all(envs_dir.join("dir.env")).unwrap();
    assert!(load_env_profile(&envs_dir, "dir").is_err());
}

#[test]
fn dotenv_rejects_interpreter_code_execution_vectors() {
    for bad in [
        "NODE_OPTIONS=--require=evil.js\n",
        "PYTHONPATH=/tmp/evil\n",
        "RUBYOPT=-r/tmp/evil.rb\n",
        "PERL5OPT=-Mevil\n",
    ] {
        assert!(parse_dotenv(bad).is_err(), "esperava rejeição para {bad}");
    }
    let ok = parse_dotenv("NODE_OPTIONS_EXTRA=1\nRUBYOPTS=2\n").unwrap();
    assert_eq!(ok.len(), 2);

    // Chave com escape ANSI deve ser sanitizada na mensagem de erro
    let err = parse_dotenv("\x1b]52;c;Zm9v\x07BAD=1\n").unwrap_err();
    assert!(!err.contains('\x1b'));
    assert!(!err.contains('\x07'));
}

#[test]
fn path_list_tags_multi_arg_add_and_dotenv_edge_cases() {
    let tmp = TempDir::new().unwrap();
    let existing_dir = tmp.path().join("ok");
    fs::create_dir_all(&existing_dir).unwrap();
    let ok_str = existing_dir.to_string_lossy().into_owned();
    let missing_pre = tmp
        .path()
        .join("missing_pre")
        .to_string_lossy()
        .into_owned();
    let missing_app = tmp
        .path()
        .join("missing_app")
        .to_string_lossy()
        .into_owned();

    let mut store = PathStore::default();
    let rep = apply_path_add(
        &mut store,
        std::slice::from_ref(&ok_str),
        &[missing_pre.clone(), "/tmp/second".to_string()],
        AddPathOptions {
            force: true,
            ..Default::default()
        },
    );
    assert_eq!(
        rep.new_path_entries,
        vec![
            missing_pre.clone(),
            "/tmp/second".to_string(),
            ok_str.clone()
        ]
    );
    assert_eq!(
        store.prepend,
        vec![missing_pre.clone(), "/tmp/second".to_string()]
    );
    store.append.push(missing_app.clone());

    let list_txt = format_path_list(&store, &[missing_pre.clone(), ok_str.clone()]);
    assert!(list_txt.contains("[persist:prepend] [ausente]"));
    assert!(list_txt.contains("[sessão]"));
    assert!(list_txt.contains("[persist:append] [ausente]"));

    // export_dir não deve ser interpretado como prefixo `export `
    let edge_env =
        "export_dir=/tmp/exports\nEMPTY_D=\"\"\nEMPTY_S=''\nMULTI=\"a\nb\"\nDUP=1\nDUP=2\n";
    let parsed = parse_dotenv(edge_env).unwrap();
    assert_eq!(
        parsed,
        vec![
            ("export_dir".to_string(), "/tmp/exports".to_string()),
            ("EMPTY_D".to_string(), String::new()),
            ("EMPTY_S".to_string(), String::new()),
            ("MULTI".to_string(), "a\nb".to_string()),
            ("DUP".to_string(), "2".to_string()),
        ]
    );
}

#[test]
fn dotenv_key_denylist_blocks_dangerous_keys_case_insensitively() {
    let blocked = [
        "_GESH_ENV_KEYS",
        "_gesh_internal",
        "GESH_BIN",
        "gesh_active",
        "BASH_FUNC_myfn",
        "bash_func_x",
        "LD_PRELOAD",
        "ld_preload",
        "LD_LIBRARY_PATH",
        "LD_AUDIT",
        "LD_DEBUG",
        "ld_custom",
        "DYLD_INSERT_LIBRARIES",
        "DYLD_LIBRARY_PATH",
        "dyld_framework_path",
        "HOME",
        "home",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_RUNTIME_DIR",
        "XDG_STATE_HOME",
        "ZDOTDIR",
        "TMPDIR",
        "PATH",
        "path",
        "CDPATH",
        "FPATH",
        "BASH_ENV",
        "bash_env",
        "ENV",
        "env",
        "BASH",
        "PROMPT_COMMAND",
        "PROMPT_DIRTRIM",
        "PS0",
        "PS1",
        "PS2",
        "PS3",
        "PS4",
        "IFS",
        "SHELLOPTS",
        "BASHOPTS",
        "GLOBIGNORE",
        "EXECIGNORE",
        "HISTFILE",
        "HISTCONTROL",
        "HISTIGNORE",
        "GLIBC_TUNABLES",
        "GCONV_PATH",
        "HOSTALIASES",
    ];

    for key in blocked {
        assert!(
            !is_safe_dotenv_key(key),
            "Chave perigosa '{key}' deveria ser bloqueada"
        );

        let dotenv_line = format!("{key}=evil_value\n");
        let err = parse_dotenv(&dotenv_line).unwrap_err();
        assert!(
            err.contains(key),
            "Erro de parse_dotenv deveria citar '{key}': {err}"
        );

        let mut nul = Vec::new();
        nul.extend_from_slice(key.as_bytes());
        nul.extend_from_slice(b"\0evil\0");
        assert!(
            parse_nul_pairs(&nul).is_err(),
            "parse_nul_pairs deveria rejeitar '{key}'"
        );

        let entries = vec![(key.to_string(), "evil".to_string())];
        assert!(
            serialize_dotenv(&entries).is_err(),
            "serialize_dotenv deveria rejeitar '{key}'"
        );
        assert!(
            format_env_shell_commands(&entries).is_err(),
            "format_env_shell_commands deveria rejeitar '{key}'"
        );
    }

    for safe in [
        "APP_NAME",
        "MY_PATH",
        "PATH_EXTRA",
        "ENV_NAME",
        "export_dir",
        "GESH",
    ] {
        assert!(
            is_safe_dotenv_key(safe),
            "Chave segura '{safe}' deveria ser permitida"
        );
    }
}

#[cfg(unix)]
#[test]
fn save_env_profile_refuses_symlink_target() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let envs_dir = tmp.path().join("envs");
    ensure_envs_dir(&envs_dir).unwrap();

    let outside = tmp.path().join("outside.env");
    fs::write(&outside, "SECRET=keep\n").unwrap();
    let link_path = envs_dir.join("dev.env");
    symlink(&outside, &link_path).unwrap();

    let err = save_env_profile(
        &envs_dir,
        "dev",
        &[("APP_NAME".to_string(), "gesh".to_string())],
        true,
    )
    .unwrap_err();
    assert!(
        err.contains("symlink"),
        "save_env_profile deveria recusar symlink: {err}"
    );
    assert_eq!(fs::read_to_string(&outside).unwrap(), "SECRET=keep\n");
}

#[test]
fn save_path_store_sets_0600_and_rejects_symlink_parent() {
    let tmp = TempDir::new().unwrap();
    let store_dir = tmp.path().join("gesh_cfg");
    let toml_path = store_dir.join("paths.toml");
    let store = PathStore {
        prepend: vec!["/opt/bin".to_string()],
        append: vec![],
    };
    save_path_store(&toml_path, &store).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir_mode = fs::symlink_metadata(&store_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = fs::symlink_metadata(&toml_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "diretório pai deve ter modo 0700");
        assert_eq!(file_mode, 0o600, "paths.toml deve ter modo 0600");

        let real_dir = tmp.path().join("real_target");
        fs::create_dir_all(&real_dir).unwrap();
        let link_dir = tmp.path().join("link_dir");
        symlink(&real_dir, &link_dir).unwrap();

        assert!(ensure_envs_dir(&link_dir).is_err());
        let err =
            atomic_write_bytes(&link_dir.join("secret.env"), b"A=1\n", Some(0o600)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
}

#[test]
fn is_sensitive_env_detects_urls_jwts_pem_and_tokens() {
    // Credential URLs
    assert!(is_sensitive_env(
        "DATABASE_URL",
        "postgres://admin:hunter2@db.example.com:5432/app"
    ));
    assert!(is_sensitive_env(
        "WEBHOOK_DEST",
        "https://user:pass@example.com/cb?next=https://other.com"
    ));
    assert!(!is_sensitive_env("PUBLIC_URL", "https://example.com/v1"));
    assert!(!is_sensitive_env(
        "DB_TEMPLATE",
        "postgres://admin:$PGPASS@localhost/db"
    ));

    // JWTs
    assert!(is_sensitive_env(
        "SESSION_DATA",
        "eyJhbGciOiJIUzI1NiJ9.eyJ1c2VyIjoiYWxpY2UifQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
    ));
    assert!(is_sensitive_env(
        "PADDED_JWT",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0=.sig12345="
    ));
    assert!(!is_sensitive_env("NOT_JWT", "eyJ.a.b"));

    // PEM headers
    assert!(is_sensitive_env(
        "CERT_BODY",
        "-----BEGIN RSA PRIVATE KEY-----\nMIIE..."
    ));
    assert!(is_sensitive_env(
        "SSH_DATA",
        "-----BEGIN OPENSSH PRIVATE KEY-----"
    ));
    assert!(!is_sensitive_env(
        "PUBLIC_CERT",
        "-----BEGIN CERTIFICATE-----"
    ));

    // Additional token prefixes and trimmed Bearer
    assert!(is_sensitive_env("GITLAB", "glpat-abc12345"));
    assert!(is_sensitive_env("SLACK_BOT", "xoxb-1234-5678"));
    assert!(is_sensitive_env("SLACK_USER", "xoxp-1234-5678"));
    assert!(is_sensitive_env("NPM", "npm_AbCdEf123456"));
    assert!(is_sensitive_env("HEADER", "  bearer mytoken123  "));

    let masked = format_env_status(
        &[
            (
                "DATABASE_URL".to_string(),
                "postgres://admin:hunter2@db.example.com:5432/app".to_string(),
            ),
            ("GITLAB".to_string(), "glpat-supersecret99".to_string()),
            ("APP_NAME".to_string(), "gesh".to_string()),
        ],
        false,
    );
    assert!(masked.contains("DATABASE_URL=post***/app"));
    assert!(masked.contains("GITLAB=glpa***et99"));
    assert!(masked.contains("APP_NAME=gesh"));
}

#[test]
fn env_cli_supports_end_of_flags_and_distinguishes_usage_errors() {
    let tmp = TempDir::new().unwrap();
    let envs_dir = tmp.path().join("envs");
    let dotenv_path = tmp.path().join("sample.env");
    fs::write(&dotenv_path, "APP_ENV=prod\nAPI_KEY=sk-proj12345678\n").unwrap();
    let dotenv_str = dotenv_path.to_string_lossy().into_owned();

    let svec = |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_string()).collect() };

    // save with `--` before profile name
    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    run_env_cli_with(
        &svec(&["save", "--from", &dotenv_str, "--", "prod"]),
        &envs_dir,
        None,
        &mut target,
    )
    .unwrap();
    assert!(envs_dir.join("prod.env").exists());

    // save with `-- -bad` must fail validation (not unknown flag)
    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    let err = run_env_cli_with(
        &svec(&["save", "--from", &dotenv_str, "--", "-bad"]),
        &envs_dir,
        None,
        &mut target,
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("Nome de perfil inválido"));

    // save with `--from-nul -- prod2`
    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    run_env_cli_with(
        &svec(&["save", "--from-nul", "--", "prod2"]),
        &envs_dir,
        Some(b"FOO\0bar\0"),
        &mut target,
    )
    .unwrap();
    assert!(envs_dir.join("prod2.env").exists());

    // use `--shell -- prod`
    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    run_env_cli_with(
        &svec(&["use", "--shell", "--", "prod"]),
        &envs_dir,
        None,
        &mut target,
    )
    .unwrap();
    let out_str = String::from_utf8(out).unwrap();
    assert!(out_str.contains("__gesh_env_apply_kv 'APP_ENV' 'prod'"));
    assert!(out_str.contains("__gesh_env_apply_kv 'API_KEY' 'sk-proj12345678'"));

    // use `-- -bad` -> profile validation error, not unknown flag
    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    let err =
        run_env_cli_with(&svec(&["use", "--", "-bad"]), &envs_dir, None, &mut target).unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("Nome de perfil inválido"));

    // use missing -> Runtime error (exit 1)
    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    let err =
        run_env_cli_with(&svec(&["use", "nonexistent"]), &envs_dir, None, &mut target).unwrap_err();
    assert_eq!(err.exit_code(), 1);

    // rm `-- prod2`
    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    run_env_cli_with(&svec(&["rm", "--", "prod2"]), &envs_dir, None, &mut target).unwrap();
    assert!(!envs_dir.join("prod2.env").exists());

    // rm `-- -bad` -> profile validation, not unknown flag
    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    let err =
        run_env_cli_with(&svec(&["rm", "--", "-bad"]), &envs_dir, None, &mut target).unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("Nome de perfil inválido"));

    // rm `--bogus` -> unknown flag (exit 2)
    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    let err =
        run_env_cli_with(&svec(&["rm", "--bogus"]), &envs_dir, None, &mut target).unwrap_err();
    assert_eq!(err.exit_code(), 2);

    // status `--from-nul --` succeeds, `-- --reveal` rejects positional arg after `--`
    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    run_env_cli_with(
        &svec(&["status", "--from-nul", "--"]),
        &envs_dir,
        Some(b"FOO\0bar\0"),
        &mut target,
    )
    .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("FOO=bar"));

    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    let err = run_env_cli_with(
        &svec(&["status", "--", "--reveal"]),
        &envs_dir,
        None,
        &mut target,
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), 2);

    // parse-stdin `--shell --` succeeds, `-- --shell` rejects positional arg after `--`
    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    run_env_cli_with(
        &svec(&["parse-stdin", "--shell", "--"]),
        &envs_dir,
        Some(b"HELLO=world\n"),
        &mut target,
    )
    .unwrap();
    assert!(String::from_utf8(out)
        .unwrap()
        .contains("__gesh_env_apply_kv 'HELLO' 'world'"));

    let mut out = Vec::new();
    let mut target = Out(Some(&mut out));
    let err = run_env_cli_with(
        &svec(&["parse-stdin", "--", "--shell"]),
        &envs_dir,
        Some(b"HELLO=world\n"),
        &mut target,
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), 2);
}

#[test]
fn ansi_and_control_chars_sanitized_in_display_but_preserved_in_shell() {
    let evil_path = "/tmp/dir\x1b[31mRED\x07\u{009b}CSI\nFAKE".to_string();
    let store = PathStore {
        prepend: vec![evil_path.clone()],
        append: vec![],
    };
    let list_txt = format_path_list(&store, std::slice::from_ref(&evil_path));
    for line in list_txt.lines() {
        assert!(
            !line.chars().any(char::is_control),
            "Linha não deveria conter caracteres de controle: {line:?}"
        );
    }
    assert!(!list_txt.contains('\x1b'));
    assert!(!list_txt.contains('\x07'));
    assert!(!list_txt.contains('\u{009b}'));

    let env_entries = vec![
        (
            "EVIL_VAL".to_string(),
            "abc\x1b]52;c;ZHVtbXk=\x07\u{009b}xyz\nNEXT=1".to_string(),
        ),
        (
            "SECRET_TOKEN".to_string(),
            "\x1b[31msecret_mid_\x07end".to_string(),
        ),
    ];
    for reveal in [false, true] {
        let status = format_env_status(&env_entries, reveal);
        for line in status.lines() {
            assert!(
                !line.chars().any(char::is_control),
                "Status (reveal={reveal}) não deveria conter controle: {line:?}"
            );
        }
        assert!(!status.contains('\x1b'));
        assert!(!status.contains('\x07'));
        assert!(!status.contains('\u{009b}'));
    }

    // `--shell` preserva valor cru dentro de aspas simples POSIX
    let shell_cmds = format_env_shell_commands(&env_entries).unwrap();
    assert!(shell_cmds.contains('\x1b'));
    assert!(shell_cmds.contains("EVIL_VAL"));
}

#[test]
fn write_to_safe_handles_broken_pipe() {
    struct MockWriter(io::ErrorKind);
    impl Write for MockWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "mock io error"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut broken = MockWriter(io::ErrorKind::BrokenPipe);
    assert!(write_to_safe(&mut broken, "hello\n").is_ok());

    let mut other = MockWriter(io::ErrorKind::PermissionDenied);
    assert_eq!(
        write_to_safe(&mut other, "hello\n").unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}
