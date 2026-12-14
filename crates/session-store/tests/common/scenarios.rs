//! What the tests have in common whose steps are files: a pair of them for each
//! scenario, in `expected_input` and `expected_output`.

use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Map, Value};
use tracing::subscriber::DefaultGuard;
use uuid::Uuid;

pub const PATIENCE: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// For this thread, which is the only one a test has.
    pub fn start(filter: &str) -> (Self, DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = session_store::log_subscriber(move || writer.clone(), filter.into());
        (log, tracing::subscriber::set_default(subscriber))
    }

    pub fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// The lines with an `event`: its fields, and the level.
    pub fn events(&self) -> Vec<Value> {
        let text = self.text();
        let lines = text.lines().filter_map(|line| {
            let mut line: Value = serde_json::from_str(line).unwrap();
            let level = line["level"].as_str().unwrap().to_lowercase();
            let Value::Object(fields) = line["fields"].take() else {
                return None;
            };
            fields.contains_key("event").then(|| {
                let mut out = Map::new();
                out.insert("level".into(), level.into());
                let mut fields: Vec<_> = fields.into_iter().collect();
                fields.retain(|(name, _)| !["message", "took_ms", "reason"].contains(&&**name));
                out.extend(fields);
                Value::Object(out)
            })
        });
        lines.collect()
    }
}

pub async fn until<F: Future<Output = bool>>(what: &str, mut done: impl FnMut() -> F) {
    let start = Instant::now();
    while !done().await {
        assert!(start.elapsed() < PATIENCE, "still waiting: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub fn folder(test: &str, name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(test)
        .join(name)
}

pub fn read(test: &str, folder_name: &str, scenario: &str) -> Vec<Value> {
    let path = folder(test, folder_name).join(format!("{scenario}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path:?}: {e}"))
}

/// `value` with each `{{name}}` replaced.
pub fn fill_in(value: &Value, saved: &HashMap<String, String>) -> Value {
    let mut text = value.to_string();
    for (name, id) in saved {
        text = text.replace(&format!("{{{{{name}}}}}"), id);
    }
    assert!(!text.contains("{{"), "unknown name: {text}");
    serde_json::from_str(&text).unwrap()
}

/// Whether `actual` is `expected`, which may have placeholders.
pub fn matches(actual: &Value, expected: &Value) -> bool {
    let is_uuid = |s: &str| Uuid::parse_str(s).is_ok();
    match (expected.as_str(), actual) {
        (Some("<uuid>"), Value::String(s)) => is_uuid(s),
        (Some("<uuids>"), Value::String(s)) => s.split(',').all(is_uuid),
        (Some("<number>"), actual) => actual.is_u64(),
        _ => match (expected, actual) {
            (Value::Object(expected), Value::Object(actual)) => {
                expected.len() == actual.len()
                    && expected
                        .iter()
                        .all(|(k, v)| actual.get(k).is_some_and(|a| matches(a, v)))
            }
            (Value::Array(expected), Value::Array(actual)) => {
                expected.len() == actual.len()
                    && expected.iter().zip(actual).all(|(e, a)| matches(a, e))
            }
            _ => expected == actual,
        },
    }
}

/// A test for each scenario, and one that each file is one.
macro_rules! scenarios {
    ($test:literal: $($name:ident),* $(,)?) => {
        $(#[tokio::test]
        async fn $name() {
            run(stringify!($name)).await;
        })*

        #[test]
        fn every_file_is_a_scenario() {
            let expected = BTreeSet::from([$(concat!(stringify!($name), ".json").to_owned()),*]);
            for name in ["expected_input", "expected_output"] {
                let files = std::fs::read_dir($crate::scenarios::folder($test, name)).unwrap();
                let files = files.map(|f| f.unwrap().file_name().into_string().unwrap());
                assert_eq!(files.collect::<BTreeSet<_>>(), expected, "{name}");
            }
        }
    };
}
pub(crate) use scenarios;
