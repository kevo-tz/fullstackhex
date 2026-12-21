//! Core business logic for FullStackHex.
//!
//! This crate is the domain layer — models, services, and use cases
//! that are independent of the web framework, database, or transport.

pub mod error;
pub mod time;

/// Feature flags controlled via environment variables.
///
/// All flags default to `false` when the env var is not set.
/// Flags are loaded once at startup and are NOT hot-reloadable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FeatureFlags {
    pub maintenance_mode: bool,
}

impl FeatureFlags {
    /// Load feature flags from environment variables.
    pub fn from_env() -> Self {
        Self {
            maintenance_mode: Self::env_bool("FEATURE_MAINTENANCE"),
        }
    }

    fn env_bool(key: &str) -> bool {
        std::env::var(key)
            .ok()
            .is_some_and(|v| v.eq_ignore_ascii_case("true") || v == "1")
    }
}

/// A user's note in the notes CRUD demo.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Note {
    pub id: String,
    pub user_id: String,
    pub title: String,
    pub body: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// Input for creating a new note.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CreateNoteInput {
    pub title: String,
    pub body: String,
}

/// Input for updating an existing note.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct UpdateNoteInput {
    pub title: String,
    pub body: String,
}

#[cfg(test)]
mod proptests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_serde_roundtrip() {
        let ts = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let note = Note {
            id: "uuid-1".into(),
            user_id: "uuid-2".into(),
            title: "Test Note".into(),
            body: "Hello world".into(),
            created_at: ts,
            updated_at: ts,
        };
        let json = serde_json::to_string(&note).unwrap();
        let deserialized: Note = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.id, "uuid-1");
        assert_eq!(deserialized.title, "Test Note");
        assert_eq!(deserialized.created_at, note.created_at);
        assert_eq!(deserialized.updated_at, note.updated_at);
    }

    // Each test uses its own variable: tests run in parallel and share the
    // process environment.
    #[test]
    fn env_bool_truthy_values() {
        unsafe { std::env::set_var("_TEST_FEATURE_TRUTHY", "true") };
        assert!(FeatureFlags::env_bool("_TEST_FEATURE_TRUTHY"));
        unsafe { std::env::set_var("_TEST_FEATURE_TRUTHY", "TRUE") };
        assert!(FeatureFlags::env_bool("_TEST_FEATURE_TRUTHY"));
        unsafe { std::env::set_var("_TEST_FEATURE_TRUTHY", "True") };
        assert!(FeatureFlags::env_bool("_TEST_FEATURE_TRUTHY"));
        unsafe { std::env::set_var("_TEST_FEATURE_TRUTHY", "1") };
        assert!(FeatureFlags::env_bool("_TEST_FEATURE_TRUTHY"));
        unsafe { std::env::remove_var("_TEST_FEATURE_TRUTHY") };
    }

    #[test]
    fn env_bool_falsy_values() {
        unsafe { std::env::set_var("_TEST_FEATURE_FALSY", "false") };
        assert!(!FeatureFlags::env_bool("_TEST_FEATURE_FALSY"));
        unsafe { std::env::set_var("_TEST_FEATURE_FALSY", "FALSE") };
        assert!(!FeatureFlags::env_bool("_TEST_FEATURE_FALSY"));
        unsafe { std::env::set_var("_TEST_FEATURE_FALSY", "0") };
        assert!(!FeatureFlags::env_bool("_TEST_FEATURE_FALSY"));
        unsafe { std::env::set_var("_TEST_FEATURE_FALSY", "") };
        assert!(!FeatureFlags::env_bool("_TEST_FEATURE_FALSY"));
        unsafe { std::env::set_var("_TEST_FEATURE_FALSY", "yes") };
        assert!(!FeatureFlags::env_bool("_TEST_FEATURE_FALSY"));
        unsafe { std::env::set_var("_TEST_FEATURE_FALSY", "random") };
        assert!(!FeatureFlags::env_bool("_TEST_FEATURE_FALSY"));
        unsafe { std::env::remove_var("_TEST_FEATURE_FALSY") };
        assert!(!FeatureFlags::env_bool("_TEST_FEATURE_FALSY"));
    }
}
