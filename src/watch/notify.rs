//! macOS desktop notifications.

use tokio::process::Command;

use crate::log::log_error;

/// Show a notification; does nothing on other systems.
pub async fn desktop(title: &str, message: &str) {
    if !cfg!(target_os = "macos") {
        return;
    }
    // Pass scraped text as an argument, never as executable AppleScript.
    let result = Command::new("osascript")
        .arg("-e")
        .arg("on run argv\n display notification (item 2 of argv) with title (item 1 of argv)\nend run")
        .arg(title)
        .arg(message)
        .status()
        .await;
    if !matches!(result, Ok(status) if status.success()) {
        log_error!("Desktop notification failed; details are in the log above.");
    }
}

/// "F14 DEXTER (blue), F155 CLAPTON (red) and 3 more".
pub fn summary<'a>(items: impl ExactSizeIterator<Item = (String, &'a str)>) -> String {
    let total = items.len();
    let shown: Vec<String> = items
        .take(3)
        .map(|(title, color)| format!("{title} ({color})"))
        .collect();
    match total.saturating_sub(shown.len()) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_caps_the_list() {
        let items = (1..=5).map(|i| (format!("F{i}"), "red"));
        assert_eq!(
            summary(items.collect::<Vec<_>>().into_iter()),
            "F1 (red), F2 (red), F3 (red) and 2 more"
        );
        assert_eq!(
            summary(vec![("F14 DEXTER".to_owned(), "blue")].into_iter()),
            "F14 DEXTER (blue)"
        );
    }
}
