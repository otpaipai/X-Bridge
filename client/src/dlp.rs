//! Client-side DLP policy gating and bilingual status presentation.
use xb_protocol::control::{ClipboardPolicy, DlpPolicy, FilePolicy};

/// Computed UI enable/disable and background-sync gating derived from a
/// negotiated [`DlpPolicy`], shadow-mode state, and active file transfer state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DlpGate {
    /// Background `Clipboard::Watch` subscription (remote -> viewer, s2c).
    pub clipboard_watch: bool,
    /// Outbound `WM_CLIPBOARDUPDATE` (`Clipboard::Write`, viewer -> remote, c2s).
    pub clipboard_outbound: bool,
    /// Menu item: "Copy remote text to this PC" (`Clipboard::Read`, s2c).
    pub menu_copy: bool,
    /// Menu item: "Send local text to remote clipboard" (`Clipboard::Write`, c2s).
    pub menu_send: bool,
    /// Menu item: "Auto-sync clipboard" toggle (disabled when clipboard is Off).
    pub menu_auto_clipboard: bool,
    /// Menu item: "Send to Inbox…" (`FileMessage::Upload`, viewer -> remote).
    pub menu_upload: bool,
    /// Menu item: "Save from Outbox…" (`FileMessage::List`/`Download`, remote -> viewer).
    pub menu_download: bool,
}

impl DlpGate {
    /// Evaluate menu item enablement and background clipboard sync flags for
    /// the active DLP policy.
    ///
    /// Direction mapping (matching `xb_protocol::control::DlpPolicy`):
    /// - `allows_clipboard_read()` = c2s (viewer -> remote `Clipboard::Write`)
    /// - `allows_clipboard_write()` = s2c (remote -> viewer `Clipboard::Read` / `Watch`)
    /// - `allows_file_upload()` = viewer -> remote (`FileMessage::Upload`)
    /// - `allows_file_download()` = remote -> viewer (`FileMessage::List` / `Download`)
    pub fn evaluate(
        policy: DlpPolicy,
        shadow: bool,
        file_idle: bool,
        auto_clipboard: bool,
    ) -> Self {
        if shadow {
            return Self {
                clipboard_watch: false,
                clipboard_outbound: false,
                menu_copy: false,
                menu_send: false,
                menu_auto_clipboard: false,
                menu_upload: false,
                menu_download: false,
            };
        }
        let allow_c2s = policy.allows_clipboard_read();
        let allow_s2c = policy.allows_clipboard_write();
        let allow_any_clip = policy.clipboard != ClipboardPolicy::Disabled;
        Self {
            clipboard_watch: auto_clipboard && allow_s2c,
            clipboard_outbound: auto_clipboard && allow_c2s,
            menu_copy: allow_s2c,
            menu_send: allow_c2s,
            menu_auto_clipboard: allow_any_clip,
            menu_upload: file_idle && policy.allows_file_upload(),
            menu_download: file_idle && policy.allows_file_download(),
        }
    }
}

pub fn clipboard_label(policy: ClipboardPolicy, zh: bool) -> &'static str {
    let (en, cn) = match policy {
        ClipboardPolicy::Bidirectional => ("Bidirectional", "双向允许"),
        ClipboardPolicy::ClientToServerOnly => ("Local -> Remote only (c2s-only)", "仅本机 → 远端"),
        ClipboardPolicy::ServerToClientOnly => ("Remote -> Local only (s2c-only)", "仅远端 → 本机"),
        ClipboardPolicy::Disabled => ("Disabled (off)", "已禁用"),
    };
    crate::i18n::pick(zh, en, cn)
}

pub fn file_label(policy: FilePolicy, zh: bool) -> &'static str {
    let (en, cn) = match policy {
        FilePolicy::Bidirectional => ("Bidirectional", "双向允许"),
        FilePolicy::UploadOnly => ("Upload only", "仅允许上传"),
        FilePolicy::DownloadOnly => ("Download only", "仅允许下载"),
        FilePolicy::Disabled => ("Disabled (off)", "已禁用"),
    };
    crate::i18n::pick(zh, en, cn)
}

pub fn summary(policy: DlpPolicy, zh: bool) -> String {
    let clip = clipboard_label(policy.clipboard, zh);
    let files = file_label(policy.files, zh);
    if zh {
        format!("剪贴板：{clip}  ·  文件传输：{files}")
    } else {
        format!("Clipboard: {clip}  ·  Files: {files}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIP_POLICIES: [ClipboardPolicy; 4] = [
        ClipboardPolicy::Bidirectional,
        ClipboardPolicy::ClientToServerOnly,
        ClipboardPolicy::ServerToClientOnly,
        ClipboardPolicy::Disabled,
    ];
    const FILE_POLICIES: [FilePolicy; 4] = [
        FilePolicy::Bidirectional,
        FilePolicy::UploadOnly,
        FilePolicy::DownloadOnly,
        FilePolicy::Disabled,
    ];

    #[test]
    fn dlp_gate_covers_all_16_clipboard_and_file_policy_combinations() {
        for clipboard in CLIP_POLICIES {
            for files in FILE_POLICIES {
                let policy = DlpPolicy { clipboard, files };

                // Active controller, file idle, auto-clipboard enabled
                let gate = DlpGate::evaluate(policy, false, true, true);
                assert_eq!(gate.menu_copy, policy.allows_clipboard_write(), "{policy}");
                assert_eq!(gate.menu_send, policy.allows_clipboard_read(), "{policy}");
                assert_eq!(
                    gate.menu_auto_clipboard,
                    clipboard != ClipboardPolicy::Disabled,
                    "{policy}"
                );
                assert_eq!(
                    gate.clipboard_watch,
                    policy.allows_clipboard_write(),
                    "watch (s2c) for {policy}"
                );
                assert_eq!(
                    gate.clipboard_outbound,
                    policy.allows_clipboard_read(),
                    "outbound (c2s) for {policy}"
                );
                assert_eq!(gate.menu_upload, policy.allows_file_upload(), "{policy}");
                assert_eq!(
                    gate.menu_download,
                    policy.allows_file_download(),
                    "{policy}"
                );

                // Auto-clipboard paused suppresses both background sync directions
                // while preserving manual menu item enablement.
                let paused = DlpGate::evaluate(policy, false, true, false);
                assert!(!paused.clipboard_watch, "{policy}");
                assert!(!paused.clipboard_outbound, "{policy}");
                assert_eq!(paused.menu_copy, gate.menu_copy, "{policy}");
                assert_eq!(paused.menu_send, gate.menu_send, "{policy}");
                assert_eq!(
                    paused.menu_auto_clipboard, gate.menu_auto_clipboard,
                    "{policy}"
                );

                // File transfer in progress disables upload/download menu items
                // regardless of FilePolicy while leaving clipboard unaffected.
                let busy = DlpGate::evaluate(policy, false, false, true);
                assert!(!busy.menu_upload, "{policy}");
                assert!(!busy.menu_download, "{policy}");
                assert_eq!(busy.menu_copy, gate.menu_copy, "{policy}");
                assert_eq!(busy.menu_send, gate.menu_send, "{policy}");

                // Shadow mode always disables every clipboard and file action.
                let shadow = DlpGate::evaluate(policy, true, true, true);
                assert_eq!(
                    shadow,
                    DlpGate {
                        clipboard_watch: false,
                        clipboard_outbound: false,
                        menu_copy: false,
                        menu_send: false,
                        menu_auto_clipboard: false,
                        menu_upload: false,
                        menu_download: false,
                    },
                    "shadow must disable all transfer controls for {policy}"
                );
            }
        }
    }

    #[test]
    fn bilingual_summary_includes_both_channels() {
        let policy = DlpPolicy {
            clipboard: ClipboardPolicy::ClientToServerOnly,
            files: FilePolicy::DownloadOnly,
        };
        let en = summary(policy, false);
        assert!(
            en.contains("c2s-only") && en.contains("Download only"),
            "{en}"
        );
        let zh = summary(policy, true);
        assert!(
            zh.contains("仅本机 → 远端") && zh.contains("仅允许下载"),
            "{zh}"
        );
    }
}
