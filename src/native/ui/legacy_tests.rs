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
