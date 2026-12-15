//! An isolated state directory disables the single-instance guard.
//!
//! This case mutates the process environment and is therefore kept in its own
//! binary.

use whalerein_hub_app::single_instance_enabled;

#[test]
fn single_instance_guard_follows_the_state_dir_override() {
    std::env::set_var("WHALEREIN_HUB_STATE_DIR", "/tmp/isolated-hub");
    assert!(!single_instance_enabled());
    std::env::remove_var("WHALEREIN_HUB_STATE_DIR");
    assert!(single_instance_enabled());
}
