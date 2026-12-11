use std::collections::BTreeMap;
use std::fs;

use tempfile::tempdir;

use super::*;
use crate::config::Protocol;

#[test]
fn generate_config_prints_a_parseable_example() {
    let cmd = Cmd::parse_from(["llmapi", "generate-config"]);
    assert!(matches!(cmd.command, Command::GenerateConfig));

    let text = example_config();
    let parsed: toml::Value = text.parse().unwrap();
    assert_eq!(parsed["default"].as_str(), Some("deepseek"));
    assert!(parsed["providers"].get("pool").is_some());
    assert!(parsed["providers"].get("deepseek").is_some());
}

#[test]
fn default_config_path_supports_all_formats() {
    let dir = tempdir().unwrap();
    let directory = dir.path().join(".config/enyo");
    fs::create_dir_all(&directory).unwrap();
    assert_eq!(
        Cmd::default_config_path_in(dir.path()),
        directory.join("llmapi.toml")
    );
    for name in ["llmapi.json", "llmapi.yml", "llmapi.toml", "llmapi.yaml"] {
        let dir = tempdir().unwrap();
        let directory = dir.path().join(".config/enyo");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(name), "").unwrap();
        assert_eq!(
            Cmd::default_config_path_in(dir.path()),
            directory.join(name)
        );
    }
}

#[test]
fn config_path_prefers_explicit_then_local_formats_then_home() {
    let dir = tempdir().unwrap();
    let directory = dir.path();
    let cmd = Cmd::parse_from(["llmapi", "list"]);
    assert_eq!(cmd.config_path_in(directory), Cmd::default_config_path());

    for (name, body, expected) in [
        (
            "config.json",
            r#"{"default":"json","providers":{"json":{"type":"chat","baseurl":"https://json.test"}}}"#,
            "json",
        ),
        (
            "config.yml",
            "default: yml\nproviders:\n  yml:\n    type: chat\n    baseurl: https://yml.test\n",
            "yml",
        ),
    ] {
        fs::write(directory.join(name), body).unwrap();
        assert_eq!(cmd.config_path_in(directory), directory.join(name));
        assert_eq!(
            Config::load(cmd.config_path_in(directory)).unwrap().default,
            expected
        );
    }

    fs::write(
        directory.join("config.yaml"),
        "default: yaml\nproviders:\n  yaml:\n    type: chat\n    baseurl: https://yaml.test\n",
    )
    .unwrap();
    assert_eq!(cmd.config_path_in(directory), directory.join("config.yaml"));
    assert_eq!(
        Config::load(cmd.config_path_in(directory)).unwrap().default,
        "yaml"
    );

    fs::write(
        directory.join("config.toml"),
        "default = 'toml'\n[providers.toml]\ntype = 'chat'\nbaseurl = 'https://toml.test'\n",
    )
    .unwrap();
    assert_eq!(cmd.config_path_in(directory), directory.join("config.toml"));
    assert_eq!(
        Config::load(cmd.config_path_in(directory)).unwrap().default,
        "toml"
    );

    let explicit = directory.join("config.yaml");
    let cmd = Cmd::parse_from(["llmapi", "list", "--config", explicit.to_str().unwrap()]);
    assert_eq!(cmd.config_path_in(directory), explicit);
    assert_eq!(
        Config::load(cmd.config_path_in(directory)).unwrap().default,
        "yaml"
    );

    let missing = directory.join("missing.yaml");
    let cmd = Cmd::parse_from(["llmapi", "--config", missing.to_str().unwrap(), "list"]);
    assert_eq!(cmd.config_path_in(directory), missing);
    assert!(Config::load(cmd.config_path_in(directory)).is_err());
}

#[test]
fn parses_required_subcommands() {
    let completion = Cmd::parse_from(["llmapi", "completion", "zsh"]);
    assert!(matches!(
        completion.command,
        Command::Completion {
            shell: Some(Shell::Zsh)
        }
    ));
    assert!(matches!(
        Cmd::parse_from(["llmapi", "comp", "fish"]).command,
        Command::Completion {
            shell: Some(Shell::Fish)
        }
    ));
    for name in ["list", "ls", "l"] {
        assert!(matches!(
            Cmd::try_parse_from(["llmapi", name]).unwrap().command,
            Command::List
        ));
    }
    assert!(matches!(
        Cmd::parse_from(["llmapi", "check"]).command,
        Command::Check(CheckArgs {
            provider: None,
            all: false,
            model: None,
            timeout: 30,
        })
    ));
    assert!(matches!(
        Cmd::parse_from([
            "llmapi",
            "check",
            "deepseek",
            "--model",
            "deepseek-chat",
            "--timeout",
            "5",
        ])
        .command,
        Command::Check(CheckArgs {
            provider: Some(_),
            all: false,
            model: Some(_),
            timeout: 5,
        })
    ));
    let add = Cmd::parse_from([
        "llmapi",
        "add",
        "deepseek",
        "--type",
        "chat",
        "--baseurl",
        "https://api.deepseek.test",
        "--apikey-stdin",
    ]);
    assert!(matches!(
        add.command,
        Command::Add(AddArgs {
            provider_type: Provider::OpenAiChat,
            apikey_stdin: true,
            ..
        })
    ));
    let interactive = Cmd::parse_from([
        "llmapi",
        "add",
        "openai",
        "--type",
        "responses",
        "--baseurl",
        "https://api.openai.test",
        "--apikey",
    ]);
    assert!(matches!(
        interactive.command,
        Command::Add(AddArgs { apikey: true, .. })
    ));
    assert!(
        Cmd::try_parse_from([
            "llmapi",
            "add",
            "openai",
            "--type",
            "responses",
            "--baseurl",
            "https://api.openai.test",
            "--apikey",
            "plaintext",
        ])
        .is_err()
    );
    let lb = Cmd::parse_from([
        "llmapi",
        "add",
        "pool",
        "--type",
        "lb",
        "--members",
        "primary,secondary",
    ]);
    assert!(matches!(
        lb.command,
        Command::Add(AddArgs {
            provider_type: Provider::Lb,
            members: Some(ref members),
            ..
        }) if members == &vec!["primary".to_string(), "secondary".to_string()]
    ));
    assert!(
        Cmd::try_parse_from([
            "llmapi",
            "add",
            "pool",
            "--type",
            "lb",
            "--members",
            "primary",
            "--baseurl",
            "https://example.test",
        ])
        .is_err()
    );
    assert!(Cmd::try_parse_from(["llmapi", "add", "pool", "--type", "lb"]).is_err());
    assert!(
        Cmd::try_parse_from([
            "llmapi",
            "add",
            "plain",
            "--type",
            "chat",
            "--baseurl",
            "https://example.test",
            "--members",
            "a,b",
        ])
        .is_err()
    );
    let remove = Cmd::parse_from(["llmapi", "rm", "deepseek"]);
    assert!(matches!(remove.command, Command::Remove(RemoveArgs { .. })));
    let default = Cmd::parse_from(["llmapi", "default", "deepseek"]);
    assert!(matches!(
        default.command,
        Command::Default { provider } if provider == "deepseek"
    ));
    assert!(matches!(
        Cmd::parse_from(["llmapi", "server"]).command,
        Command::Server(_)
    ));
}

#[test]
fn add_and_default_commands_persist_config() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let add = Cmd::parse_from([
        "llmapi",
        "--config",
        path.to_str().unwrap(),
        "add",
        "deepseek",
        "--type",
        "chat",
        "--baseurl",
        "https://api.deepseek.test/",
    ]);
    let Command::Add(args) = &add.command else {
        unreachable!()
    };
    add.add(args).unwrap();

    let add_openai = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "add",
        "openai",
        "--type",
        "responses",
        "--baseurl",
        "https://api.openai.test/v1",
    ]);
    let Command::Add(args) = &add_openai.command else {
        unreachable!()
    };
    add_openai.add(args).unwrap();

    let default = Cmd::parse_from(["llmapi", "-c", path.to_str().unwrap(), "default", "openai"]);
    let Command::Default { provider } = &default.command else {
        unreachable!()
    };
    default.set_default(provider).unwrap();

    let config = Config::load(path).unwrap();
    assert_eq!(config.default, "openai");
    assert_eq!(config.providers.len(), 2);
}

#[test]
fn remove_command_deletes_provider_and_reselects_default() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let mut config = Config::default();
    config
        .add_provider(
            "first".into(),
            ProviderConfig::upstream(Protocol::OpenAiChat, "https://first.test", None),
        )
        .unwrap();
    config
        .add_provider(
            "second".into(),
            ProviderConfig::upstream(Protocol::OpenAiChat, "https://second.test", None),
        )
        .unwrap();
    config.save(&path).unwrap();

    let cmd = Cmd::parse_from(["llmapi", "-c", path.to_str().unwrap(), "rm", "first"]);
    let Command::Remove(args) = &cmd.command else {
        unreachable!()
    };
    cmd.remove(args).unwrap();

    let config = Config::load(&path).unwrap();
    assert_eq!(config.default, "second");
    assert_eq!(config.providers.len(), 1);
}

#[test]
fn provider_list_marks_default_without_api_keys() {
    let config = Config {
        instance_id: None,
        server: "127.0.0.1:8080".into(),
        access_log: false,
        cors: true,
        usage_db: Default::default(),
        injects: Default::default(),
        api_key: None,
        default: "deepseek".into(),
        providers: BTreeMap::from([(
            "deepseek".into(),
            ProviderConfig::upstream(
                Protocol::OpenAiChat,
                "https://api.deepseek.test",
                Some("sk-secret".into()),
            ),
        )]),
    };

    let output = format_provider_list(&config);

    assert!(output.contains("deepseek"));
    assert!(output.contains("openai-chat"));
    assert!(output.contains("https://api.deepseek.test"));
    let row = output
        .lines()
        .find(|line| line.contains("| deepseek "))
        .unwrap();
    assert_eq!(row.rsplit('|').nth(1).unwrap().trim(), "*");
    assert!(!output.contains('\t'));
    assert!(!output.contains("sk-secret"));
}

#[test]
fn server_overrides_parse() {
    let cmd = Cmd::parse_from([
        "llmapi",
        "server",
        "--server",
        "127.0.0.1:9090",
        "--default",
        "openai",
    ]);
    let Command::Server(args) = cmd.command else {
        unreachable!()
    };
    assert_eq!(args.server.as_deref(), Some("127.0.0.1:9090"));
    assert_eq!(args.default.as_deref(), Some("openai"));

    let mut config = Config {
        instance_id: None,
        server: "127.0.0.1:8080".into(),
        access_log: false,
        cors: true,
        usage_db: Default::default(),
        injects: Default::default(),
        api_key: None,
        default: "deepseek".into(),
        providers: BTreeMap::from([
            (
                "deepseek".into(),
                ProviderConfig::upstream(Protocol::OpenAiChat, "https://deepseek.test", None),
            ),
            (
                "openai".into(),
                ProviderConfig::upstream(Protocol::OpenAiResponses, "https://openai.test", None),
            ),
        ]),
    };
    args.apply_to(&mut config).unwrap();
    assert_eq!(config.server, "127.0.0.1:9090");
    assert_eq!(config.default, "openai");

    let missing = Cmd::parse_from(["llmapi", "server", "--default", "missing"]);
    let Command::Server(args) = missing.command else {
        unreachable!()
    };
    assert!(args.apply_to(&mut config).is_err());
    assert_eq!(config.default, "openai");
}

#[test]
fn set_rejects_unavailable_provider_without_rewriting_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    fs::write(
        &path,
        "default: deepseek\nproviders:\n  deepseek:\n    type: chat\n    baseurl: https://example.test\n",
    )
    .unwrap();
    let before = fs::read_to_string(&path).unwrap();
    for (provider, error_hint) in [
        ("missing", "provider not found"),
        ("codex", "injects.codex"),
    ] {
        let cmd = Cmd::parse_from(["llmapi", "-c", path.to_str().unwrap(), "default", provider]);
        let Command::Default { provider } = &cmd.command else {
            unreachable!()
        };
        assert!(
            cmd.set_default(provider)
                .unwrap_err()
                .to_string()
                .contains(error_hint)
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }
}

#[test]
fn add_lb_command_persists_members_and_list_shows_them() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    for (name, protocol) in [("primary", "chat"), ("secondary", "responses")] {
        let cmd = Cmd::parse_from([
            "llmapi",
            "-c",
            path.to_str().unwrap(),
            "add",
            name,
            "--type",
            protocol,
            "--baseurl",
            &format!("https://{name}.test/v1"),
        ]);
        let Command::Add(args) = &cmd.command else {
            unreachable!()
        };
        cmd.add(args).unwrap();
    }
    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "add",
        "pool",
        "--type",
        "lb",
        "--members",
        "secondary,primary",
    ]);
    let Command::Add(args) = &cmd.command else {
        unreachable!()
    };
    cmd.add(args).unwrap();

    let config = Config::load(&path).unwrap();
    assert_eq!(
        config.providers["pool"].as_lb().unwrap().members,
        ["secondary", "primary"]
    );
    assert!(config.providers["pool"].as_upstream().is_none());

    let output = format_provider_list(&config);
    let row = output
        .lines()
        .find(|line| line.contains("| pool "))
        .unwrap();
    assert!(row.contains("lb"));
    assert!(row.contains("secondary, primary"));
    assert!(!output.contains("sk-secret"));

    // Credentials embedded in a configured URL are redacted for display.
    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "add",
        "secured",
        "--type",
        "chat",
        "--baseurl",
        "https://user:pass@secured.test/v1?api_key=sk-hidden",
    ]);
    let Command::Add(args) = &cmd.command else {
        unreachable!()
    };
    cmd.add(args).unwrap();
    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "add",
        "secured-extra",
        "--type",
        "chat",
        "--baseurl",
        "https:///alice:s3cr3t@secured.test/v1",
    ]);
    let Command::Add(args) = &cmd.command else {
        unreachable!()
    };
    cmd.add(args).unwrap();
    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "add",
        "secured-network",
        "--type",
        "chat",
        "--baseurl",
        "//alice:s3cr3t@secured.test/v1",
    ]);
    let Command::Add(args) = &cmd.command else {
        unreachable!()
    };
    cmd.add(args).unwrap();
    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "add",
        "secured-ftp",
        "--type",
        "chat",
        "--baseurl",
        "ftp://alice:s3cr3t@secured.test/v1",
    ]);
    let Command::Add(args) = &cmd.command else {
        unreachable!()
    };
    cmd.add(args).unwrap();
    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "add",
        "secured-ftp-extra",
        "--type",
        "chat",
        "--baseurl",
        "ftp://alice:s3cr3t@secured.test:bad/v1",
    ]);
    let Command::Add(args) = &cmd.command else {
        unreachable!()
    };
    cmd.add(args).unwrap();
    let output = format_provider_list(&Config::load(&path).unwrap());
    assert!(
        output.contains("https://***@secured.test/v1?api_key=***"),
        "{output}"
    );
    assert!(output.contains("***@secured.test/v1"), "{output}");
    assert!(output.contains("https://***@secured.test/v1"), "{output}");
    assert!(output.contains("ftp://***@secured.test/v1"), "{output}");
    assert!(output.contains("ftp://***@secured.test:bad/v1"), "{output}");
    assert!(!output.contains("user:pass"), "{output}");
    assert!(!output.contains("sk-hidden"), "{output}");
    assert!(!output.contains("alice"), "{output}");
    assert!(!output.contains("s3cr3t"), "{output}");

    let default = Cmd::parse_from(["llmapi", "-c", path.to_str().unwrap(), "default", "pool"]);
    let Command::Default { provider } = &default.command else {
        unreachable!()
    };
    default.set_default(provider).unwrap();
    assert_eq!(Config::load(&path).unwrap().default, "pool");
}

#[test]
fn add_rejects_invalid_lb_without_rewriting_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("llmapi.yaml");
    let cmd = Cmd::parse_from([
        "llmapi",
        "-c",
        path.to_str().unwrap(),
        "add",
        "pool",
        "--type",
        "lb",
        "--members",
        "missing",
    ]);
    let Command::Add(args) = &cmd.command else {
        unreachable!()
    };
    assert!(cmd.add(args).is_err());
    assert!(!path.exists());
}
