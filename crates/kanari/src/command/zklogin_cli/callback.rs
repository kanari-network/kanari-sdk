// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Loopback callback page served by `kanari zklogin login` at
//! `127.0.0.1:<port>/callback` while it waits for the Google redirect.
//!
//! The design lives in `callback.html` (embedded via `include_str!`);
//! this module only fills its placeholders. Styling follows
//! `kanariexplorer` (`app/globals.css` tokens, pill header, lime CTA,
//! dot-noise, dark-mode values) and is self-contained (no external
//! assets) so it works offline on loopback.

/// `callback.html` with `__PLACEHOLDER__` tokens, filled by [`callback_page`].
const TEMPLATE: &str = include_str!("callback.html");

const CHECK_ORB: &str = r##"<svg viewBox="0 0 24 24" width="30" height="30" fill="none" aria-hidden="true"><path d="M5 12.5l4.5 4.5L19 7.5" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round" stroke-width="2.6"/></svg>"##;
const ALERT_ORB: &str = r##"<svg viewBox="0 0 24 24" width="30" height="30" fill="none" aria-hidden="true"><path d="M12 5v9M12 17.8v.4" stroke="currentColor" stroke-linecap="round" stroke-width="2.6"/></svg>"##;

/// User-facing copy for one outcome of the login redirect.
struct PageText {
    /// CSS modifier suffix: `success` or `error`.
    status: &'static str,
    status_label: &'static str,
    orb: &'static str,
    title: &'static str,
    accent: &'static str,
    message: &'static str,
    terminal_line: &'static str,
    hint: &'static str,
    page_title: &'static str,
}

const SUCCESS: PageText = PageText {
    status: "success",
    status_label: "Signed in",
    orb: CHECK_ORB,
    title: "Logged",
    accent: "in",
    message: "You can close this tab and return to the CLI.",
    terminal_line: "signed in — return to the terminal",
    hint: "Your session was saved by the CLI and is ready to use.",
    page_title: "Kanari zkLogin — Logged in",
};

const FAILURE: PageText = PageText {
    status: "error",
    status_label: "Login failed",
    orb: ALERT_ORB,
    title: "Login",
    accent: "failed",
    message: "Something went wrong while signing in. Return to the CLI and try again.",
    terminal_line: "login failed — see the terminal for details",
    hint: "You can close this tab and return to the CLI to retry.",
    page_title: "Kanari zkLogin — Login failed",
};

/// Escape text for interpolation into the callback page.
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Render the callback page for a login outcome. On failure, `detail`
/// (the CLI-side error) is shown in an alert box; it is HTML-escaped
/// because it can embed text derived from the redirect request.
pub(crate) fn callback_page(success: bool, detail: Option<&str>) -> String {
    let text = if success { &SUCCESS } else { &FAILURE };
    let detail_block = match (success, detail) {
        (false, Some(detail)) => {
            format!("<div class=\"error-box\" role=\"alert\">{}</div>", escape_html(detail))
        }
        _ => String::new(),
    };
    TEMPLATE
        .replace("__PAGE_TITLE__", text.page_title)
        .replace("__STATUS_LABEL__", text.status_label)
        .replace("__STATUS__", text.status)
        .replace("__ORB__", text.orb)
        .replace("__TITLE__", text.title)
        .replace("__ACCENT__", text.accent)
        .replace("__MESSAGE__", text.message)
        .replace("__DETAIL__", &detail_block)
        .replace("__TERMINAL_LINE__", text.terminal_line)
        .replace("__BUTTON__", "Close this tab")
        .replace("__HINT__", text.hint)
}

#[cfg(test)]
mod tests {
    use super::callback_page;

    #[test]
    fn callback_page_success_matches_explorer_theme() {
        let page = callback_page(true, None);
        // Explorer tokens (kanariexplorer/app/globals.css) are inlined.
        for needle in [
            "#f7f4eb",
            "#c8f43d",
            "#7868da",
            "Logged",
            "You can close this tab and return to the CLI.",
        ] {
            assert!(page.contains(needle), "callback page missing {needle}");
        }
        assert!(!page.contains("__"), "unreplaced placeholder in callback page");
    }

    #[test]
    fn callback_page_failure_escapes_detail_html() {
        let page = callback_page(false, Some("<script>alert(1)</script>&\"x\""));
        assert!(page.contains("Login"));
        assert!(page.contains("&lt;script&gt;"));
        assert!(!page.contains("<script>alert(1)</script>"));
        assert!(!page.contains("__"), "unreplaced placeholder in callback page");
    }
}
