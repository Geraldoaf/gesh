use crate::cli_args::*;
use crate::format::{format_forget_report, format_stats_report, format_suggest_report};
use gesh_engine::{EngineStats, ForgetReport, Suggestion, SuggestionSource};
use tempfile::TempDir;

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn parse_forget_args_variants() {
    assert_eq!(
        parse_forget_args(&svec(&["--help"])),
        Ok(ForgetAction::Help)
    );
    assert_eq!(
        parse_forget_args(&svec(&["--exact", "-n", "secret_cmd"])),
        Ok(ForgetAction::Run {
            pattern: "secret_cmd".to_string(),
            exact: true,
            dry_run: true,
        })
    );
    assert_eq!(
        parse_forget_args(&svec(&["--", "--token=abc"])),
        Ok(ForgetAction::Run {
            pattern: "--token=abc".to_string(),
            exact: false,
            dry_run: false,
        })
    );
    assert!(parse_forget_args(&[]).is_err());
    assert!(parse_forget_args(&svec(&["--bogus", "pat"])).is_err());
}

#[test]
fn parse_gc_args_variants() {
    assert_eq!(parse_gc_args(&svec(&["-h"])), Ok(GcAction::Help));
    assert_eq!(
        parse_gc_args(&svec(&["--days", "30", "--max-entries=5000", "--dry-run"])),
        Ok(GcAction::Run {
            max_age_days: Some(30),
            max_entries: Some(5000),
            dry_run: true,
        })
    );
    assert!(parse_gc_args(&[]).is_err());
    assert!(parse_gc_args(&svec(&["-n"])).is_err());
    assert!(parse_gc_args(&svec(&["--days", "abc"])).is_err());
}

#[test]
fn cli_usage_parsers_return_exit_2_on_syntax_errors() {
    assert_eq!(parse_init_args(&[]), Ok(InitAction::Bash));
    assert_eq!(parse_init_args(&svec(&["bash"])), Ok(InitAction::Bash));
    assert_eq!(parse_init_args(&svec(&["--help"])), Ok(InitAction::Help));
    assert_eq!(parse_init_args(&svec(&["zsh"])).unwrap_err().exit_code(), 2);

    assert_eq!(
        parse_config_args(&svec(&["init"])),
        Ok(ConfigAction::Init { force: false })
    );
    assert_eq!(
        parse_config_args(&svec(&["init", "--force"])),
        Ok(ConfigAction::Init { force: true })
    );
    assert_eq!(parse_config_args(&[]).unwrap_err().exit_code(), 2);
    assert_eq!(
        parse_config_args(&svec(&["init", "--bogus"]))
            .unwrap_err()
            .exit_code(),
        2
    );

    assert_eq!(
        parse_record_args(&svec(&["/tmp", "-1", "false"])),
        Ok(RecordAction::Run {
            pwd: "/tmp",
            exit_code: -1,
            cmd: "false",
        })
    );
    assert_eq!(
        parse_record_args(&svec(&["/tmp", "not_int", "echo"]))
            .unwrap_err()
            .exit_code(),
        2
    );
    assert_eq!(
        parse_record_args(&svec(&["/tmp", "0"]))
            .unwrap_err()
            .exit_code(),
        2
    );
}

#[test]
fn init_config_at_is_atomic_0600_and_rejects_symlink_parent() {
    let tmp = TempDir::new().unwrap();
    let cfg_dir = tmp.path().join("gesh_cfg");
    let cfg_path = cfg_dir.join("config.toml");

    init_config_at(&cfg_path, false).unwrap();
    assert!(cfg_path.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir_mode = std::fs::symlink_metadata(&cfg_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::symlink_metadata(&cfg_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        let err = init_config_at(&cfg_path, false).unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().contains("--force"));

        std::fs::write(&cfg_path, "custom = true\n").unwrap();
        init_config_at(&cfg_path, true).unwrap();
        let file_mode_after = std::fs::symlink_metadata(&cfg_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode_after, 0o600);

        let real_dir = tmp.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let link_dir = tmp.path().join("link");
        symlink(&real_dir, &link_dir).unwrap();
        assert!(init_config_at(&link_dir.join("config.toml"), false).is_err());
    }
}

#[test]
fn report_formatters_sanitize_ansi_and_control_chars() {
    let stats = EngineStats {
        unique_commands: 1,
        total_directories: 1,
        top_directories: vec![("/tmp/evil\x1b[31m\x07\u{009b}\ndir".to_string(), 5)],
        top_commands: vec![("echo \x1b]52;c;YQ==\x07ok".to_string(), 3)],
        wal_bytes: 100,
        snapshot_bytes: None,
    };
    let stats_txt = format_stats_report(&stats);
    for line in stats_txt.lines() {
        assert!(!line.chars().any(char::is_control), "stats line: {line:?}");
    }

    let suggestions = vec![Suggestion {
        command: "curl \x1b[31mhttp://example.com\x07".to_string(),
        score: 1.0,
        count: 2,
        last_used: 0,
        source: SuggestionSource::ExactDir,
    }];
    let suggest_txt = format_suggest_report(&suggestions);
    for line in suggest_txt.lines() {
        assert!(
            !line.chars().any(char::is_control),
            "suggest line: {line:?}"
        );
    }

    let forget = ForgetReport {
        matched_events: 1,
        matched_unique_commands: 1,
        sample_commands: vec!["secret\x1b[2J\x07\u{009b}".to_string()],
    };
    let forget_txt = format_forget_report(&forget, true);
    for line in forget_txt.lines() {
        assert!(!line.chars().any(char::is_control), "forget line: {line:?}");
    }
}
