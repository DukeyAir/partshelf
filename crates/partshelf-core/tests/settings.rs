//! The settings file and where the token goes.

use partshelf_core::config::Config;

#[test]
fn token_stays_in_a_private_file_without_a_keyring() {
    let tmp = tempfile::tempdir().unwrap();
    // SAFETY: the only test in this binary, so nothing reads the environment meanwhile.
    unsafe {
        std::env::set_var("PARTSHELF_HOME", tmp.path());
        std::env::set_var("PARTSHELF_NO_KEYRING", "1");
        std::env::remove_var("PARTSHELF_TOKEN");
    }
    let mut config = Config::load();
    config.forgejo_url = "https://git.example.org/".into();
    config.token = "secret-token".into();
    config.save().unwrap();

    let file = tmp.path().join("config.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("secret-token"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let again = Config::load();
    assert_eq!(again.effective_token(), "secret-token");
    assert_eq!(again.base_url(), "https://git.example.org");
    assert!(!again.token_in_keyring());

    // Without a token in the settings, the environment's is used.
    let mut empty = again.clone();
    empty.forget_token().unwrap();
    assert!(!std::fs::read_to_string(&file).unwrap().contains("secret-token"));
    unsafe { std::env::set_var("PARTSHELF_TOKEN", "from-env") };
    assert_eq!(Config::load().effective_token(), "from-env");
}
