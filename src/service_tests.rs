use super::*;
use std::path::Path;

fn plist(bin: &str) -> String {
    launchd_plist(&AppContext::for_test(Path::new("/tmp/ab"), Path::new(bin)))
}

#[test]
fn launchd_plist_runs_the_server_and_restarts_on_failure() {
    let plist = plist("/opt/agent-berth");
    assert!(plist.contains("<string>com.agent-berth.server</string>"));
    assert!(plist.contains("<string>/opt/agent-berth</string>"));
    assert!(plist.contains("<string>server</string>"));
    assert!(plist.contains("<key>RunAtLoad</key>"));
    assert!(plist.contains("<key>SuccessfulExit</key>\n        <false/>"));
    assert!(plist.contains("<key>ThrottleInterval</key>\n    <integer>2</integer>"));
}

#[test]
fn launchd_plist_escapes_the_binary_path() {
    assert!(plist("/opt/a & b/<berth>").contains("<string>/opt/a &amp; b/&lt;berth&gt;</string>"));
}
