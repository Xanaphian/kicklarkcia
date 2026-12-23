//! Tools run in their own working folder, so every path given to them must be absolute.
//! Alone in this file because it changes the working folder of the whole process.

use kicklarkcia_core::{CoreConfig, CoreService};

#[test]
fn a_relative_data_folder_becomes_absolute() {
    let tmp = tempfile::TempDir::new().unwrap();
    let before = std::env::current_dir().unwrap();
    std::env::set_current_dir(tmp.path()).unwrap();
    let core = CoreService::new(CoreConfig::new("data")).unwrap();
    std::env::set_current_dir(before).unwrap();

    assert!(core.data_dir().is_absolute());
    assert!(core.data_dir().join("work").is_dir());
}
