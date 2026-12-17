//! Environment-variable lookup abstraction for pure, testable configuration.

use std::collections::BTreeMap;

/// Read-only environment variable lookup.
pub trait EnvLookup: Send + Sync {
    /// Returns the UTF-8 value of `key`, or `None` if unset or non-UTF-8.
    fn get(&self, key: &str) -> Option<String>;

    /// Returns all UTF-8 environment variables whose key starts with `prefix`
    /// in deterministic key order, skipping entries with non-UTF-8 keys or
    /// values (and never materializing unrelated variables).
    fn vars_with_prefix(&self, prefix: &str) -> BTreeMap<String, String>;
}

/// Production [`EnvLookup`] backed by [`std::env::var`] and [`std::env::vars_os`].
#[derive(Debug, Default, Clone, Copy)]
pub struct OsEnv;

impl EnvLookup for OsEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn vars_with_prefix(&self, prefix: &str) -> BTreeMap<String, String> {
        let mut matched = BTreeMap::new();
        for (raw_key, raw_value) in std::env::vars_os() {
            let Ok(key) = raw_key.into_string() else {
                continue;
            };
            if !key.starts_with(prefix) {
                continue;
            }
            if let Ok(value) = raw_value.into_string() {
                matched.insert(key, value);
            }
        }
        matched
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::BTreeMap;

    use super::EnvLookup;

    #[derive(Default, Clone)]
    pub(crate) struct MapEnv(BTreeMap<String, String>);

    impl MapEnv {
        pub(crate) fn from_pairs<const N: usize>(pairs: [(&str, &str); N]) -> Self {
            Self(
                pairs
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect(),
            )
        }
    }

    impl std::fmt::Debug for MapEnv {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MapEnv")
                .field("keys", &self.0.keys().collect::<Vec<_>>())
                .finish_non_exhaustive()
        }
    }

    impl EnvLookup for MapEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }

        fn vars_with_prefix(&self, prefix: &str) -> BTreeMap<String, String> {
            self.0
                .iter()
                .filter(|(k, _)| k.starts_with(prefix))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::MapEnv;
    use super::*;

    #[test]
    fn map_env_reads_keys_prefixes_and_redacts_values_in_debug() {
        let env = MapEnv::from_pairs([
            ("SECRET_TOKEN", "sentinel-do-not-leak"),
            ("LC_ALL", "C.UTF-8"),
            ("LC_CTYPE", "en_US.UTF-8"),
            ("XDG_CONFIG_HOME", "/tmp/xdg"),
        ]);
        assert_eq!(
            env.get("SECRET_TOKEN").as_deref(),
            Some("sentinel-do-not-leak")
        );
        assert_eq!(env.get("MISSING"), None);
        let lc = env.vars_with_prefix("LC_");
        assert_eq!(lc.len(), 2);
        assert_eq!(lc.get("LC_ALL").map(String::as_str), Some("C.UTF-8"));
        assert_eq!(lc.get("LC_CTYPE").map(String::as_str), Some("en_US.UTF-8"));
        let debug = format!("{env:?}");
        assert!(debug.contains("SECRET_TOKEN"));
        assert!(!debug.contains("sentinel-do-not-leak"));
    }

    #[test]
    fn os_env_returns_none_for_unlikely_unset_var() {
        assert_eq!(
            OsEnv.get("SECONDCHAIR_TEST_DEFINITELY_UNSET_VAR_9F3A"),
            None
        );
        assert!(
            OsEnv
                .vars_with_prefix("SECONDCHAIR_TEST_DEFINITELY_UNSET_PREFIX_9F3A_")
                .is_empty()
        );
    }
}
