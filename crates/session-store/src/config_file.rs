//! Static tenancy and token config loaded from the TOML file named by
//! `SESSION_STORE_CONFIG` (AD-15 / AD-16 simplified).
//!
//! A token's `sha256` is the lowercase hex SHA-256 of the full `sst_…`
//! string. Hashes are never logged: `TokenConfig`'s `Debug` redacts them.

use std::{
    collections::{BTreeSet, HashSet},
    fmt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Deserializer, de::Error as _};
use thiserror::Error;
use uuid::Uuid;

use crate::auth::{Role, Scope};

#[derive(Debug, Error)]
pub enum ConfigFileError {
    #[error("cannot read config file {path}: {source}")]
    Unreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot parse config file {path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("{entry}: duplicate org id {org_id}")]
    DuplicateOrg { entry: String, org_id: Uuid },
    #[error("{entry}: references unknown org {org_id}")]
    UnknownOrg { entry: String, org_id: Uuid },
    #[error("{entry}: duplicate member of org {org_id}")]
    DuplicateMember { entry: String, org_id: Uuid },
    #[error("{entry}: role name must not be blank or have spaces around it")]
    InvalidRoleName { entry: String },
    #[error("{entry}: duplicate role name")]
    DuplicateRole { entry: String },
    #[error("{entry}: scope {scope} is for machine tokens, not for users")]
    MachineScope { entry: String, scope: &'static str },
    #[error("{entry}: references unknown role {role:?}")]
    UnknownRole { entry: String, role: String },
    #[error("{entry}: duplicate token id {token_id}")]
    DuplicateToken { entry: String, token_id: Uuid },
    #[error("{entry}: sha256 must be exactly 64 hex characters")]
    InvalidHash { entry: String },
    #[error("{entry}: sha256 duplicates the hash of {other}")]
    DuplicateHash { entry: String, other: String },
    #[error("{entry}: personal token needs all_projects = true or a non-empty project_ids")]
    PersonalTokenWithoutScope { entry: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    LocalServer,
    Personal,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrgConfig {
    pub id: Uuid,
    pub name: String,
}

/// Adds a role, or replaces the built-in one of the same name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleConfig {
    pub name: String,
    #[serde(deserialize_with = "wire_scopes")]
    pub scopes: BTreeSet<Scope>,
}

/// Reads scopes in their wire form, such as `sessions:read`.
fn wire_scopes<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeSet<Scope>, D::Error> {
    Vec::<String>::deserialize(d)?
        .iter()
        .map(|s| s.parse().map_err(D::Error::custom))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberConfig {
    pub org_id: Uuid,
    pub provider: String,
    pub provider_user_id: String,
    /// The name of a `[[roles]]` entry or of a built-in role.
    pub role: String,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenConfig {
    pub id: Uuid,
    pub name: String,
    pub org_id: Uuid,
    pub kind: TokenKind,
    /// Lowercase hex SHA-256 of the full `sst_…` token.
    pub sha256: String,
    #[serde(default)]
    pub all_projects: bool,
    #[serde(default)]
    pub project_ids: Vec<Uuid>,
}

impl fmt::Debug for TokenConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenConfig")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("org_id", &self.org_id)
            .field("kind", &self.kind)
            .field("sha256", &"<redacted>")
            .field("all_projects", &self.all_projects)
            .field("project_ids", &self.project_ids)
            .finish()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenancyConfig {
    #[serde(default)]
    pub orgs: Vec<OrgConfig>,
    #[serde(default)]
    pub roles: Vec<RoleConfig>,
    #[serde(default)]
    pub members: Vec<MemberConfig>,
    #[serde(default)]
    pub tokens: Vec<TokenConfig>,
}

impl TenancyConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigFileError> {
        let raw = std::fs::read_to_string(path).map_err(|source| ConfigFileError::Unreadable {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&raw, path)
    }

    /// Parses and validates the TOML text. `path` is used in messages only.
    pub fn parse(raw: &str, path: &Path) -> Result<Self, ConfigFileError> {
        let mut cfg: Self = toml::from_str(raw).map_err(|e| {
            // Location only: `e.to_string()` would echo the source line, which
            // may hold a token hash.
            let location = e
                .span()
                .map(|span| {
                    let line = raw[..span.start].matches('\n').count() + 1;
                    format!(" (line {line})")
                })
                .unwrap_or_default();
            ConfigFileError::Parse {
                path: path.to_path_buf(),
                message: format!("{}{location}", e.message()),
            }
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// The role called `name`: the configured one, else the built-in one.
    pub fn role(&self, name: &str) -> Option<Role> {
        match self.roles.iter().find(|r| r.name == name) {
            Some(r) => Some(Role {
                name: r.name.clone(),
                scopes: r.scopes.clone(),
            }),
            None => Role::builtin(name),
        }
    }

    fn validate(&mut self) -> Result<(), ConfigFileError> {
        let mut org_ids = HashSet::new();
        for (i, org) in self.orgs.iter().enumerate() {
            if !org_ids.insert(org.id) {
                return Err(ConfigFileError::DuplicateOrg {
                    entry: format!("orgs[{i}] ({:?})", org.name),
                    org_id: org.id,
                });
            }
        }

        let mut role_names = HashSet::new();
        for (i, role) in self.roles.iter().enumerate() {
            let entry = format!("roles[{i}] ({:?})", role.name);
            if role.name.is_empty() || role.name.trim() != role.name {
                return Err(ConfigFileError::InvalidRoleName { entry });
            }
            if !role_names.insert(role.name.as_str()) {
                return Err(ConfigFileError::DuplicateRole { entry });
            }
            if let Some(scope) = role.scopes.iter().find(|s| !s.allowed_for_users()) {
                return Err(ConfigFileError::MachineScope {
                    entry,
                    scope: scope.as_str(),
                });
            }
        }

        let mut members = HashSet::new();
        for (i, m) in self.members.iter().enumerate() {
            let entry = format!(
                "members[{i}] (provider {:?}, provider_user_id {:?})",
                m.provider, m.provider_user_id
            );
            if !org_ids.contains(&m.org_id) {
                return Err(ConfigFileError::UnknownOrg {
                    entry,
                    org_id: m.org_id,
                });
            }
            if self.role(&m.role).is_none() {
                return Err(ConfigFileError::UnknownRole {
                    entry,
                    role: m.role.clone(),
                });
            }
            if !members.insert((m.org_id, m.provider.as_str(), m.provider_user_id.as_str())) {
                return Err(ConfigFileError::DuplicateMember {
                    entry,
                    org_id: m.org_id,
                });
            }
        }

        let mut token_ids = HashSet::new();
        let mut hashes: Vec<(String, String)> = Vec::new();
        for (i, t) in self.tokens.iter_mut().enumerate() {
            let entry = format!("tokens[{i}] (id {}, name {:?})", t.id, t.name);
            if !org_ids.contains(&t.org_id) {
                return Err(ConfigFileError::UnknownOrg {
                    entry,
                    org_id: t.org_id,
                });
            }
            if !token_ids.insert(t.id) {
                return Err(ConfigFileError::DuplicateToken {
                    entry,
                    token_id: t.id,
                });
            }
            if t.sha256.len() != 64 || !t.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(ConfigFileError::InvalidHash { entry });
            }
            t.sha256.make_ascii_lowercase();
            if let Some((other, _)) = hashes.iter().find(|(_, h)| *h == t.sha256) {
                return Err(ConfigFileError::DuplicateHash {
                    entry,
                    other: other.clone(),
                });
            }
            if t.kind == TokenKind::Personal && !t.all_projects && t.project_ids.is_empty() {
                return Err(ConfigFileError::PersonalTokenWithoutScope { entry });
            }
            hashes.push((entry, t.sha256.clone()));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORG_A: &str = "11111111-1111-4111-8111-111111111111";
    const ORG_B: &str = "22222222-2222-4222-8222-222222222222";
    const UNKNOWN: &str = "99999999-9999-4999-8999-999999999999";
    const HASH: &str = "0000000000000000000000000000000000000000000000000000000000000001";

    fn parse(raw: &str) -> Result<TenancyConfig, ConfigFileError> {
        TenancyConfig::parse(raw, Path::new("test.toml"))
    }

    fn orgs() -> String {
        format!(
            r#"
[[orgs]]
id = "{ORG_A}"
name = "Org A"

[[orgs]]
id = "{ORG_B}"
name = "Org B"
"#
        )
    }

    fn token(id: &str, kind: &str, sha: &str, extra: &str) -> String {
        format!(
            r#"
[[tokens]]
id = "{id}"
name = "t"
org_id = "{ORG_A}"
kind = "{kind}"
sha256 = "{sha}"
{extra}
"#
        )
    }

    #[test]
    fn valid_config_parses() {
        let raw = format!(
            r#"{}
[[members]]
org_id = "{ORG_A}"
provider = "github"
provider_user_id = "42"
role = "admin"
{}{}"#,
            orgs(),
            token(
                "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                "local_server",
                &HASH.to_uppercase(),
                ""
            ),
            token(
                "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                "personal",
                &HASH.replace('1', "2"),
                &format!("project_ids = [\"{ORG_B}\"]")
            ),
        );
        let cfg = parse(&raw).unwrap();
        assert_eq!(cfg.orgs.len(), 2);
        assert_eq!(cfg.members[0].role, "admin");
        assert_eq!(cfg.tokens[0].kind, TokenKind::LocalServer);
        // Hashes are normalized to lowercase.
        assert_eq!(cfg.tokens[0].sha256, HASH);
        assert!(!format!("{:?}", cfg.tokens[0]).contains(HASH));
    }

    #[test]
    fn example_config_is_valid() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("session-store.example.toml");
        let cfg = TenancyConfig::load(&path).unwrap();
        assert_eq!(cfg.orgs.len(), 1);
        assert_eq!(cfg.members.len(), 1);
        assert_eq!(cfg.tokens.len(), 1);
    }

    #[test]
    fn unreadable_file_names_the_path() {
        let err = TenancyConfig::load(Path::new("/definitely/not/here.toml")).unwrap_err();
        assert!(matches!(err, ConfigFileError::Unreadable { .. }));
        assert!(err.to_string().contains("/definitely/not/here.toml"));
    }

    #[test]
    fn malformed_toml_is_rejected() {
        let err = parse("[[orgs]\nid=").unwrap_err();
        assert!(matches!(err, ConfigFileError::Parse { .. }));
    }

    #[test]
    fn parse_error_names_line_without_echoing_source() {
        let secret = "ab".repeat(32);
        let raw = format!("[[orgs]]\nid = \"x\"\nname = \"A\"\nbogus = \"{secret}\" oops\n");
        let msg = parse(&raw).unwrap_err().to_string();
        assert!(msg.contains("line 4"), "{msg}");
        assert!(!msg.contains(&secret), "{msg}");
    }

    #[test]
    fn duplicate_org_is_rejected() {
        let raw = format!("{}\n[[orgs]]\nid = \"{ORG_A}\"\nname = \"Again\"\n", orgs());
        let err = parse(&raw).unwrap_err();
        assert!(matches!(err, ConfigFileError::DuplicateOrg { .. }));
        assert!(err.to_string().contains("orgs[2]"));
    }

    #[test]
    fn member_with_unknown_org_is_rejected() {
        let raw = format!(
            "{}\n[[members]]\norg_id = \"{UNKNOWN}\"\nprovider = \"github\"\nprovider_user_id = \"7\"\nrole = \"member\"\n",
            orgs()
        );
        let err = parse(&raw).unwrap_err();
        assert!(matches!(err, ConfigFileError::UnknownOrg { .. }));
        assert!(err.to_string().contains("members[0]"));
    }

    #[test]
    fn token_with_unknown_org_is_rejected() {
        let raw = format!(
            "{}{}",
            orgs(),
            token(
                "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                "local_server",
                HASH,
                ""
            )
            .replace(ORG_A, UNKNOWN)
        );
        let err = parse(&raw).unwrap_err();
        assert!(matches!(err, ConfigFileError::UnknownOrg { .. }));
        assert!(err.to_string().contains("tokens[0]"));
    }

    #[test]
    fn bad_hash_is_rejected() {
        for bad in [&HASH[1..], &HASH.replace('0', "g")[..], "abc"] {
            let raw = format!(
                "{}{}",
                orgs(),
                token(
                    "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                    "local_server",
                    bad,
                    ""
                )
            );
            let err = parse(&raw).unwrap_err();
            assert!(matches!(err, ConfigFileError::InvalidHash { .. }), "{bad}");
            assert!(err.to_string().contains("tokens[0]"));
            assert!(!err.to_string().contains(bad));
        }
    }

    #[test]
    fn personal_token_without_scope_is_rejected() {
        let raw = format!(
            "{}{}",
            orgs(),
            token(
                "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                "personal",
                HASH,
                "all_projects = false\nproject_ids = []"
            )
        );
        let err = parse(&raw).unwrap_err();
        assert!(matches!(
            err,
            ConfigFileError::PersonalTokenWithoutScope { .. }
        ));
        assert!(err.to_string().contains("tokens[0]"));
    }

    #[test]
    fn personal_token_with_all_projects_is_accepted() {
        let raw = format!(
            "{}{}",
            orgs(),
            token(
                "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                "personal",
                HASH,
                "all_projects = true"
            )
        );
        assert!(parse(&raw).is_ok());
    }

    #[test]
    fn duplicate_token_id_and_hash_are_rejected() {
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let raw = format!(
            "{}{}{}",
            orgs(),
            token(id, "local_server", HASH, ""),
            token(id, "local_server", &HASH.replace('1', "2"), "")
        );
        assert!(matches!(
            parse(&raw).unwrap_err(),
            ConfigFileError::DuplicateToken { .. }
        ));

        let raw = format!(
            "{}{}{}",
            orgs(),
            token(id, "local_server", HASH, ""),
            token(
                "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                "local_server",
                HASH,
                ""
            )
        );
        assert!(matches!(
            parse(&raw).unwrap_err(),
            ConfigFileError::DuplicateHash { .. }
        ));
    }

    #[test]
    fn unknown_role_is_rejected() {
        let raw = format!(
            "{}\n[[members]]\norg_id = \"{ORG_A}\"\nprovider = \"github\"\nprovider_user_id = \"7\"\nrole = \"owner\"\n",
            orgs()
        );
        let err = parse(&raw).unwrap_err();
        assert!(matches!(err, ConfigFileError::UnknownRole { .. }));
        let msg = err.to_string();
        assert!(msg.contains("members[0]") && msg.contains("owner"), "{msg}");
    }

    fn role(name: &str, scopes: &str) -> String {
        format!("\n[[roles]]\nname = \"{name}\"\nscopes = [{scopes}]\n")
    }

    #[test]
    fn builtin_roles_need_no_config() {
        let cfg = parse(&orgs()).unwrap();
        assert_eq!(
            cfg.role("admin").unwrap().scopes,
            BTreeSet::from([
                Scope::SessionsRead,
                Scope::TokensManage,
                Scope::AdminReindex
            ])
        );
        assert_eq!(
            cfg.role("member").unwrap().scopes,
            BTreeSet::from([Scope::SessionsRead, Scope::TokensManage])
        );
        assert_eq!(cfg.role("viewer"), None);
    }

    #[test]
    fn configured_roles_add_to_and_replace_builtin_ones() {
        let raw = format!(
            "{}{}{}\n[[members]]\norg_id = \"{ORG_A}\"\nprovider = \"github\"\nprovider_user_id = \"7\"\nrole = \"viewer\"\n",
            orgs(),
            role("viewer", r#""sessions:read""#),
            role("member", ""),
        );
        let cfg = parse(&raw).unwrap();
        assert_eq!(
            cfg.role("viewer").unwrap().scopes,
            BTreeSet::from([Scope::SessionsRead])
        );
        assert_eq!(cfg.role("member").unwrap().scopes, BTreeSet::new());
        assert_eq!(cfg.role("admin"), Role::builtin("admin"));
    }

    #[test]
    fn bad_roles_are_rejected() {
        for name in ["", " ", "viewer "] {
            let err = parse(&role(name, "")).unwrap_err();
            assert!(
                matches!(err, ConfigFileError::InvalidRoleName { .. }),
                "{name:?}"
            );
        }

        let err = parse(&role("viewer", "").repeat(2)).unwrap_err();
        assert!(matches!(err, ConfigFileError::DuplicateRole { .. }));
        assert!(err.to_string().contains("roles[1]"));

        for scope in ["sessions:write", "tokens:agent"] {
            let err = parse(&role("bot", &format!("\"{scope}\""))).unwrap_err();
            assert!(matches!(err, ConfigFileError::MachineScope { .. }));
            assert!(err.to_string().contains(scope));
        }

        let err = parse(&role("viewer", r#""sessions:raed""#)).unwrap_err();
        assert!(matches!(err, ConfigFileError::Parse { .. }));
        let msg = err.to_string();
        assert!(
            msg.contains("unknown scope") && msg.contains("line 4"),
            "{msg}"
        );
    }
}
