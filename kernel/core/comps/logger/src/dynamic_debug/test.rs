// SPDX-License-Identifier: MPL-2.0

use alloc::{format, string::ToString};

use ostd::prelude::*;

use super::*;

#[ktest]
fn policy_registration_is_exclusive() {
    init();
    assert!(dynamic_debug::register_level_updater(|_| Err(UpdateError::Unavailable)).is_none());
    let original = ostd::log::max_level();
    write_control("clear; -p").unwrap();
    ostd::log::try_set_max_level(LevelFilter::Debug).unwrap();
    assert!(snapshot().sites.iter().all(|site| !site.enabled));
    write_control("clear").unwrap();
    assert!(snapshot().sites.iter().all(|site| site.enabled));
    ostd::log::try_set_max_level(original).unwrap();
}

#[ktest]
fn indexed_updates_match_full_rule_replay() {
    assert!(dynamic_debug::is_ready());
    init();
    write_control("clear").unwrap();
    let original_level = ostd::log::max_level();
    let catalog = catalog();
    assert!(!catalog.sites.is_empty());
    for command in [
        "file \"*\" +p",
        "module \"*\" +p",
        "func \"*\" +p",
        "file \"*dynamic?debug*\" module \"*logger*\" func \"*test*\" +p",
        "file \"*?*\" module \"*?*\" func \"*?*\" +p",
        "module \"no_such_module*\" +p",
        "func \"*::missing?\" +p",
        "file \"*\" line \"1-4294967295\" +p",
    ] {
        let Command::Add(selector, _, _) = parse(command).unwrap() else {
            unreachable!()
        };
        let mut indexed = catalog.matching(&selector);
        indexed.sort_unstable();
        let scanned: Vec<_> = catalog
            .sites
            .iter()
            .enumerate()
            .filter(|(_, site)| selector.matches(site))
            .map(|(index, _)| SiteId(index))
            .collect();
        assert_eq!(indexed, scanned, "{command}");
    }
    for step in 0..128 {
        let site = catalog.sites[step % catalog.sites.len()];
        let command = match step % 10 {
            0 => format_rule(
                &Selector {
                    file: Some(FileSelector {
                        pattern: site.file().into(),
                        lines: None,
                    }),
                    module: None,
                    function: None,
                },
                true,
            ),
            1 => format_rule(
                &Selector {
                    file: None,
                    module: Some(site.module().into()),
                    function: None,
                },
                false,
            ),
            2 => format_rule(
                &Selector {
                    file: None,
                    module: None,
                    function: Some(site.func().into()),
                },
                true,
            ),
            3 => format_rule(
                &Selector {
                    file: Some(FileSelector {
                        pattern: site.file().into(),
                        lines: Some((site.line(), site.line())),
                    }),
                    module: None,
                    function: None,
                },
                false,
            ),
            4 => alloc::format!("file \"*\" line \"{}\" +p; module \"*\" -p", site.line()),
            5 => {
                let id = snapshot().rules[0].id();
                alloc::format!("delete {id}; func \"*\" +p")
            }
            6 => "file \"*\" -p; clear; module \"*\" +p".to_string(),
            7 => {
                let before = snapshot();
                let next_id = STATE.lock().next_id;
                assert!(write_control("+p; delete 0").is_err());
                assert!(write_control("clear; -p; invalid").is_err());
                assert_eq!(STATE.lock().next_id, next_id);
                let after = snapshot();
                assert_eq!(before.rules.len(), after.rules.len());
                for (before, after) in before.rules.iter().zip(&after.rules) {
                    assert_eq!(before.id(), after.id());
                    assert_eq!(before.command(), after.command());
                }
                for (before, after) in before.sites.iter().zip(&after.sites) {
                    assert_eq!(before.enabled, after.enabled);
                }
                "func \"*\" -p".to_string()
            }
            8 => {
                ostd::log::try_set_max_level(LevelFilter::Debug).unwrap();
                "file * line \"4294967295\" +p".to_string()
            }
            _ => {
                ostd::log::try_set_max_level(LevelFilter::Info).unwrap();
                "clear".to_string()
            }
        };
        write_control(&command).unwrap();
        let snapshot = snapshot();
        for site in snapshot.sites {
            assert_eq!(
                site.enabled,
                effective(&snapshot.rules, site.descriptor, ostd::log::max_level()),
                "step {}",
                step
            );
        }
        // Compare exact, wildcard and combined index lookup with a full scan.
        if let Ok(Command::Add(selector, _, _)) = parse(&command) {
            let mut indexed = catalog.matching(&selector);
            indexed.sort_unstable();
            let scanned: Vec<_> = catalog
                .sites
                .iter()
                .enumerate()
                .filter(|(_, site)| selector.matches(site))
                .map(|(index, _)| SiteId(index))
                .collect();
            assert_eq!(indexed, scanned);
        }
    }
    write_control("clear").unwrap();
    // Exercise both append and multi-command paths at the rule limit.
    let next_id = STATE.lock().next_id;
    STATE.lock().next_id = u64::MAX;
    assert_eq!(write_control("+p"), Err(ControlError::LimitExceeded));
    assert_eq!(write_control("+p; -p"), Err(ControlError::LimitExceeded));
    assert!(snapshot().rules.is_empty());
    assert_eq!(STATE.lock().next_id, u64::MAX);
    STATE.lock().next_id = next_id;
    for _ in 0..8 {
        write_control(&"file * line \"4294967295\" -p;".repeat(MAX_RULES / 8)).unwrap();
    }
    assert_eq!(snapshot().rules.len(), MAX_RULES);
    let next_id = STATE.lock().next_id;
    assert_eq!(write_control("+p"), Err(ControlError::LimitExceeded));
    assert_eq!(write_control("+p; clear"), Err(ControlError::LimitExceeded));
    assert_eq!(STATE.lock().next_id, next_id);
    assert_eq!(snapshot().rules.len(), MAX_RULES);
    write_control("clear; module \"*\" -p").unwrap();
    let batch: Vec<_> = snapshot().sites.iter().map(|site| site.enabled).collect();
    write_control("clear").unwrap();
    write_control("module \"*\" -p").unwrap();
    let single: Vec<_> = snapshot().sites.iter().map(|site| site.enabled).collect();
    assert_eq!(single, batch);
    write_control("clear").unwrap();
    ostd::log::try_set_max_level(original_level).unwrap();
}

#[ktest]
fn wildcard_backtracking_and_full_match() {
    assert!(glob("*::net*::?pen", "aster_core::network::open"));
    assert!(glob("*a*b", "aaaaab"));
    assert!(!glob("net", "network"));
    assert!(!glob("?", ""));
    assert!(glob("*", ""));
}

#[ktest]
fn parser_rejects_ambiguous_selectors() {
    for input in [
        "",
        "file \"a\" file \"b\" +p",
        "file * line \"0\" +p",
        "file * line \"9-2\" +p",
        "file * line \"3\" line \"4\" +p",
        "func +p",
        "delete nope",
        "line 8-12 +p",
        "module foo line \"8\" +p",
    ] {
        assert!(matches!(parse(input), Err(ControlError::InvalidInput)));
    }
    assert!(matches!(
        parse("file \"*\" line \"2-9\" +p"),
        Ok(Command::Add(_, true, _))
    ));
    assert!(matches!(parse("-p"), Ok(Command::Add(_, false, _))));
}

#[ktest]
fn parser_round_trips_quoted_function_names() {
    let function = "<ostd::mm::heap::AllocDispatch as core::alloc::global::GlobalAlloc>::alloc";
    let command = alloc::format!("func \"{function}\" +p");
    let Command::Add(selector, enabled, text) = parse(&command).unwrap() else {
        unreachable!()
    };
    assert!(enabled);
    assert_eq!(selector.function.as_deref(), Some(function));
    assert_eq!(text, command);
    assert!(matches!(
        parse("func \"unterminated +p"),
        Err(ControlError::InvalidInput)
    ));
}

#[ktest]
fn command_separators_inside_quotes_are_preserved() {
    let commands = split_commands("func \"path;with\\\"quote\" +p; clear").unwrap();
    assert_eq!(commands, ["func \"path;with\\\"quote\" +p", "clear"]);
    assert_eq!(
        split_commands("func \"unterminated; clear"),
        Err(ControlError::InvalidInput)
    );
}

#[ktest]
fn quoted_values_preserve_escapes_and_rule_replay() {
    for function in ["<Type as Trait>::method", "函数::method", ""] {
        let selector = Selector {
            file: None,
            module: None,
            function: Some(function.to_string()),
        };
        let command = format_rule(&selector, true);
        assert!(!command.contains(['\n', '\r', '\t']));
        assert_eq!(split_commands(&command).unwrap().len(), 1);
        let Command::Add(parsed, enabled, text) = parse(&command).unwrap() else {
            unreachable!()
        };
        assert!(enabled);
        assert_eq!(parsed.function.as_deref(), Some(function));
        assert_eq!(text, command);
    }
    for path in [
        "dir with spaces/file.rs",
        "path;with\nnewline\tand\rcarriage_return",
        "path\\with\"quotes",
        "",
    ] {
        let selector = Selector {
            file: Some(FileSelector {
                pattern: path.to_string(),
                lines: None,
            }),
            module: None,
            function: None,
        };
        let command = format_rule(&selector, true);
        assert!(!command.contains(['\n', '\r', '\t']));
        assert_eq!(split_commands(&command).unwrap().len(), 1);
        let Command::Add(parsed, enabled, text) = parse(&command).unwrap() else {
            unreachable!()
        };
        assert!(enabled);
        assert_eq!(
            parsed.file.as_ref().map(|file| file.pattern.as_str()),
            Some(path)
        );
        assert_eq!(text, command);
    }
    let Command::Add(selector, enabled, _) =
        parse(r#"file "dir with spaces\\file.rs" func "<T as U>::f" line "2-9" -p"#).unwrap()
    else {
        unreachable!()
    };
    assert!(!enabled);
    assert_eq!(
        selector.file.as_ref().map(|file| file.pattern.as_str()),
        Some("dir with spaces\\file.rs")
    );
    assert_eq!(selector.function.as_deref(), Some("<T as U>::f"));
    assert_eq!(selector.file.unwrap().lines, Some((2, 9)));
    assert_eq!(
        tokenize(r#"file "path\unknown" +p"#).unwrap()[1].value,
        "path\\unknown"
    );
    assert!(tokenize("file \"trailing\\").is_err());
    assert_eq!(
        split_commands("file \"a;b\nc\" +p;\nclear").unwrap(),
        ["file \"a;b\nc\" +p", "", "clear"]
    );
}

#[ktest]
fn normalized_length_limit_keeps_rules_replayable() {
    // Raw unquoted input is exactly MAX_COMMAND_BYTES, but adding quotes
    // during normalization pushes it over MAX_COMMAND_BYTES.
    let prefix = "func ";
    let suffix = " +p";
    let padding = MAX_COMMAND_BYTES - prefix.len() - suffix.len();
    let unquoted = format!("{prefix}{}{suffix}", "a".repeat(padding));
    assert_eq!(unquoted.len(), MAX_COMMAND_BYTES);
    assert!(matches!(parse(&unquoted), Err(ControlError::LimitExceeded)));

    // Escaping backslashes expands the normalized command beyond the limit.
    let escaped = format!("file {}{suffix}", "\\".repeat(MAX_COMMAND_BYTES / 2));
    assert!(escaped.len() < MAX_COMMAND_BYTES);
    assert!(matches!(parse(&escaped), Err(ControlError::LimitExceeded)));
}

#[ktest]
fn selector_values_allow_optional_quotes() {
    for command in [
        "file path/to/file.rs +p",
        "module aster_core::net* -p",
        "func plain::function +p",
        "line 8-12 file * +p",
        "file \"path/to/file.rs\" +p",
        "module \"aster_core::net*\" -p",
        "func \"plain::function\" +p",
        "file * line \"8-12\" +p",
    ] {
        assert!(
            matches!(parse(command), Ok(Command::Add(_, _, _))),
            "{command}"
        );
    }
    for command in [
        "\"func\" \"name\" +p",
        "func \"name\" \"+p\"",
        "func pre\"name\" +p",
        "func \"name\"post +p",
        "func \"a\"\"b\" +p",
        "func \"\"\"\" +p",
        "\"clear\"",
        "delete \"1\"",
    ] {
        assert!(
            matches!(parse(command), Err(ControlError::InvalidInput)),
            "{command}"
        );
    }
    assert!(matches!(parse("clear"), Ok(Command::Clear)));
    assert!(matches!(parse("delete 1"), Ok(Command::Delete(1))));
    assert!(matches!(parse("+p"), Ok(Command::Add(_, true, _))));
    assert!(matches!(parse("-p"), Ok(Command::Add(_, false, _))));
}

trait FunctionSelectionProbe {
    fn log();
}

struct TraitProbe;

impl FunctionSelectionProbe for TraitProbe {
    #[inline(never)]
    fn log() {
        ostd::debug!("trait function selection probe");
    }
}

#[ktest]
fn quoted_trait_selector_updates_only_matching_sites() {
    assert!(dynamic_debug::is_ready());
    init();
    write_control("clear").unwrap();
    TraitProbe::log();
    let site = catalog()
        .sites
        .iter()
        .find(|site| {
            site.func().contains(" as ") && site.func().ends_with("FunctionSelectionProbe>::log")
        })
        .expect("the trait method must be registered with its full Rust name");
    let command = format_rule(
        &Selector {
            file: None,
            module: None,
            function: Some(site.func().to_string()),
        },
        false,
    );
    write_control(&command).unwrap();
    assert!(!site.enabled());
    write_control(&command.replace("-p", "+p")).unwrap();
    let before = snapshot();
    assert!(site.enabled());
    for actual in &before.sites {
        assert_eq!(
            actual.enabled,
            actual.descriptor.func() == site.func()
                || ostd::log::max_level().is_enabled(Level::Debug)
        );
    }
    let next_id = STATE.lock().next_id;
    for invalid in [
        "clear; func plain name +p",
        "clear; line 8-12 +p",
        "clear; func \"unterminated +p",
        "clear; func \"trailing\\",
        "clear; func \"valid name\" +p; invalid",
    ] {
        assert_eq!(write_control(invalid), Err(ControlError::InvalidInput));
        assert_eq!(STATE.lock().next_id, next_id);
        let after = snapshot();
        assert_eq!(after.rules.len(), before.rules.len());
        for (old, new) in before.rules.iter().zip(&after.rules) {
            assert_eq!(old.id(), new.id());
            assert_eq!(old.command(), new.command());
        }
        for (old, new) in before.sites.iter().zip(&after.sites) {
            assert_eq!(old.enabled, new.enabled);
        }
    }
    write_control("clear").unwrap();
}
