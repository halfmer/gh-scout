use std::path::PathBuf;

use gh_scout::AppConfig;

#[test]
fn example_config_and_relative_dictionary_load() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("config.toml");
    let config = AppConfig::load(Some(&path)).expect("example config");
    assert_eq!(config.search.max_queries, 6);
    assert!(!config.ai.enabled);
    assert!(config.dictionary.terms.iter().any(|rule| {
        rule.triggers.iter().any(|trigger| trigger == "逻辑分析仪")
            && rule.english.iter().any(|term| term == "logic analyzer")
    }));
}
