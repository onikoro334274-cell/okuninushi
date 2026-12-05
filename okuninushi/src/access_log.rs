//! Structured server log for existence-hiding 404s.
//!
//! The security policy (docs/security.md section 2.2 / T-1)
//! answers non-members with the same 404 as a nonexistent project
//! on every surface — web, API and git — and that response must
//! NOT change: splitting it would let an outsider enumerate
//! project keys. What the operator needs instead is a reliable
//! server-side record of the real reason.
//!
//! An earlier version added an ad-hoc `eprintln!` for the API surface only.
//! This module is the shared, structured form used by all three
//! surfaces: one line, space-separated `key=value` fields, so the
//! log stays greppable, e.g.
//!
//! ```text
//! grep 'access_denied' okuninushi.log
//! grep 'access_denied.*project_key=demo' okuninushi.log
//! ```
//!
//! Why not an admin screen: the existing audit views are
//! purpose-specific stores (maintenance_log is per-repository git
//! maintenance, plugin_audit is per-plugin), and there is no
//! general access-log store to aggregate into. Adding a new
//! persistent audit table for this one event was judged out of
//! scope for this event; the structured log line carries the same fields
//! (surface, user, project, remedy) an admin view would show.

use crate::db::{Project, User};

/// Format one denial line. Pure (no I/O) so the shape is unit
/// testable. Logins and project keys are slugs (lowercase ASCII,
/// digits, `-`, `_`), so plain `key=value` fields cannot be
/// confused by embedded spaces.
pub fn format_not_member(surface: &str, user: &User, project: &Project) -> String {
    format!(
        "okuninushi: access_denied surface={surface} reason=not_member \
         user_login={} user_id={} project_key={} project_id={} \
         remedy=\"okuninushi add-project-member {} {}\"",
        user.login, user.id, project.key, project.id, user.login, project.key
    )
}

/// Record a non-member denial in the server log. Callers invoke
/// this only when the project EXISTS but the caller is not a
/// member (a genuinely missing project is not a denial and is
/// not logged, which also keeps probing noise down to real
/// membership problems).
pub fn log_not_member(surface: &str, user: &User, project: &Project) {
    eprintln!("{}", format_not_member(surface, user, project));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Project, User};

    fn fixture() -> (User, Project) {
        let user = User {
            id: 7,
            login: "worker1".to_string(),
            display_name: "Worker".to_string(),
            password_hash: String::new(),
            is_admin: false,
            is_ai: true,
            locale: "ja".to_string(),
            unread_notifications: 0,
        };
        let project = Project {
            id: 3,
            key: "demo".to_string(),
            name: "Demo".to_string(),
            description: String::new(),
            owner_id: 1,
            wip_limit: 0,
            ai_merge_allowed: true,
            ai_direct_push_allowed: true,
        };
        (user, project)
    }

    #[test]
    fn denial_line_is_structured_and_greppable() {
        let (user, project) = fixture();
        let line = format_not_member("api", &user, &project);
        assert!(line.contains("access_denied"), "{line}");
        assert!(line.contains("surface=api"), "{line}");
        assert!(line.contains("reason=not_member"), "{line}");
        assert!(line.contains("user_login=worker1"), "{line}");
        assert!(line.contains("user_id=7"), "{line}");
        assert!(line.contains("project_key=demo"), "{line}");
        assert!(line.contains("project_id=3"), "{line}");
        assert!(
            line.contains("okuninushi add-project-member worker1 demo"),
            "{line}"
        );
        // One physical line: no embedded newlines to break grep.
        assert!(!line.contains('\n'), "{line}");
    }
}
