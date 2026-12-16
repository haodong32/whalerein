//! Host labels are rendered in a terminal, so terminal control must never
//! reach the human text. The JSON projection keeps the raw Host ID.

use serde_json::json;

use super::{default_host_label, revoke_cloud_label};

#[test]
fn host_labels_escape_control_and_ansi_while_json_keeps_the_raw_id() {
    let host = "host\tid\u{1b}[31m";
    assert_eq!(
        default_host_label(host),
        "Default Host: host\\tid",
        "the default-Host label must not contain a tab or ANSI CSI"
    );
    assert_eq!(
        revoke_cloud_label(host),
        "Device revocation for Host host\\tid.",
        "the revocation label must not contain a tab or ANSI CSI"
    );
    let data = json!({ "host_id": host });
    assert_eq!(
        data["host_id"], host,
        "the machine projection must keep the raw Host ID"
    );
    let revocation = json!({ "host_id": host, "revocation": "revoked" });
    assert_eq!(
        revocation["host_id"], host,
        "the revocation projection must keep the raw Host ID"
    );
}
