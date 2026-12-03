use std::fs;
use std::path::{Path, PathBuf};

use auryn::cache::SessionCache;
use auryn::config::AppConfig;
use auryn::providers::{
    Provider, claude::ClaudeProvider, codex::CodexProvider, copilot::CopilotProvider,
    fake::FakeProvider, gemini::GeminiProvider,
};

fn copy_tree(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn provider(name: &str, root: PathBuf) -> Box<dyn Provider> {
    match name {
        "claude" => Box::new(ClaudeProvider::new(Some(root))),
        "codex" => Box::new(CodexProvider::new(Some(root))),
        "copilot" => Box::new(CopilotProvider::new(Some(root))),
        "gemini" => Box::new(GeminiProvider::new(Some(root))),
        "fake" => Box::new(FakeProvider::new(Some(root))),
        _ => unreachable!(),
    }
}

#[test]
fn providers_deliver_the_first_result_before_parsing_the_remaining_files() {
    for name in ["claude", "codex", "copilot", "gemini", "fake"] {
        let dir = tempfile::tempdir().unwrap();
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        copy_tree(&fixtures, dir.path());
        let provider = provider(name, dir.path().to_path_buf());
        let config = AppConfig::default();
        let expected = provider.scan(&config).unwrap();
        assert!(expected.len() >= 2, "{name}");
        let mut visited = Vec::new();
        provider
            .visit_sessions(&config, &mut SessionCache::disabled(), &mut |session| {
                for other in &expected {
                    if other.source_path != session.source_path {
                        fs::write(&other.source_path, "invalid conversation").unwrap();
                    }
                }
                visited.push(session);
            })
            .unwrap();
        assert_eq!(
            visited.len(),
            1,
            "{name} collected sessions before visiting"
        );
    }
}

#[test]
fn providers_stop_after_the_consumer_cancels() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    for name in ["claude", "codex", "copilot", "gemini", "fake"] {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        let provider = provider(name, root);
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut cache = SessionCache::disabled();
        cache.set_cancellation(Arc::clone(&cancelled));
        let mut count = 0;
        provider
            .visit_sessions(&AppConfig::default(), &mut cache, &mut |_| {
                count += 1;
                cancelled.store(true, Ordering::Relaxed);
            })
            .unwrap();
        assert_eq!(count, 1, "{name}");
    }
}
