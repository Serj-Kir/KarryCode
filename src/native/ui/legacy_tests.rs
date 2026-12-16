use std::collections::BTreeSet;

pub(crate) const ENTRIES: [&str; 35] = [
    "/theme",
    "/agents",
    "/continue",
    "/header",
    "/project",
    "/browser",
    "/cd",
    "/setting",
    "/tools",
    "/search",
    "/permissions",
    "/provider",
    "/model",
    "/skills",
    "/mcp",
    "/plan",
    "/diagnose",
    "/code",
    "/sessions",
    "/new",
    "/temporary",
    "/clear",
    "/undo",
    "/status",
    "/reasoning",
    "/init",
    "/help",
    "/quit",
    "/exit",
    "/tasks",
    "/config",
    "/creator",
    "/extensions",
    "/panels",
    "/compact",
];

#[test]
fn tui12_01_old_paths() {
    assert_eq!(ENTRIES.len(), 35);
    assert_eq!(ENTRIES.into_iter().collect::<BTreeSet<_>>().len(), 35);
    for name in ENTRIES {
        assert!(super::resolves(name), "{name}");
    }
    for name in ["/providers", "/models", "/web"] {
        assert!(super::resolves(name), "{name}");
    }
    assert!(!super::resolves("/__desktop_stop"));
    assert!(!super::resolves("/conflict"));
}

#[test]
fn tui12_02_legacy_routes_and_arguments() {
    use crate::native::catalog::{Scope, parse, route_for_test};

    for name in ENTRIES {
        let expected = if name == "/quit" { "/exit" } else { name };
        assert_eq!(
            route_for_test(name, Scope::normal()),
            Some(expected),
            "{name}"
        );
    }

    // Aliases and arguments from the compatibility map
    assert_eq!(parse("/models"), Some(("/model", "")));
    assert_eq!(parse("/providers"), Some(("/provider", "")));
    assert_eq!(parse("/web"), Some(("/search", "")));
    assert_eq!(parse("/settings"), Some(("/setting", "")));
    assert_eq!(parse("/model default"), Some(("/model", "default")));
    assert_eq!(parse("/plan cancel"), Some(("/plan", "cancel")));
    assert_eq!(parse("/reasoning high"), Some(("/reasoning", "high")));
    assert_eq!(parse("/reasoning default"), Some(("/reasoning", "default")));
    assert_eq!(
        parse("/cd Папка С Пробелами"),
        Some(("/cd", "Папка С Пробелами"))
    );
    assert_eq!(parse("/search Rust TUI"), Some(("/search", "Rust TUI")));
    assert_eq!(parse("/web Rust TUI"), Some(("/search", "Rust TUI")));
    assert_eq!(
        parse("/panels StatusPanel"),
        Some(("/panels", "StatusPanel"))
    );

    // Recovery (--safe) scope: only help, status, clear, continue, exit, quit
    let safe_allowed: BTreeSet<&str> =
        ["/help", "/status", "/clear", "/continue", "/exit", "/quit"]
            .into_iter()
            .collect();
    for name in ENTRIES {
        let routed = route_for_test(name, Scope::recovery());
        if safe_allowed.contains(name) {
            assert!(routed.is_some(), "expected {name} allowed in recovery");
        } else {
            assert!(routed.is_none(), "expected {name} blocked in recovery");
        }
    }

    // Plan mode restrictions preserved
    for allowed in [
        "/plan",
        "/plan cancel",
        "/code",
        "/help",
        "/header",
        "/theme",
        "/agents",
        "/tools",
        "/tasks",
        "/config",
        "/setting",
        "/settings",
        "/cd",
        "/cd src",
        "/status",
        "/continue",
        "/quit",
        "/exit",
        "/model",
        "/model default",
        "/models",
        "/provider",
        "/providers",
        "/reasoning",
        "/reasoning high",
        "/new",
        "/sessions",
        "/temporary",
        "/clear",
        "/compact",
    ] {
        assert!(
            route_for_test(allowed, Scope::plan()).is_some(),
            "expected {allowed} allowed in plan"
        );
    }
    for blocked in [
        "/permissions",
        "/mcp",
        "/skills",
        "/search",
        "/web",
        "/browser",
        "/project",
        "/creator",
        "/extensions",
        "/panels",
        "/diagnose",
        "/undo",
        "/init",
    ] {
        assert!(
            route_for_test(blocked, Scope::plan()).is_none(),
            "expected {blocked} blocked in plan"
        );
    }

    // Unknown strings rejected
    for unknown in [
        "/unknown",
        "/modelX",
        "/help extra",
        "/__desktop_stop",
        "/conflict",
        "/build",
    ] {
        assert_eq!(route_for_test(unknown, Scope::normal()), None, "{unknown}");
    }
}
