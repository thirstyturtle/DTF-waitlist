use branca::Branca;
use rocket::{
    http::{Header, Status},
    request::{FromRequest, Outcome, Request},
    Response,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

static COOKIE_NAME: &str = "authToken";

lazy_static::lazy_static! {
    static ref ACCESS_LEVELS: BTreeMap<String, BTreeSet<String>> = build_access_levels();
}

pub struct AuthenticatedAccount {
    pub id: i64,
    pub access: &'static std::collections::BTreeSet<String>,
    pub window_character_id: Option<i64>,
}

#[derive(Debug)]
pub enum AuthenticationError {
    MissingCookie,
    InvalidToken,
    DatabaseError(sqlx::Error),
}

#[derive(Debug)]
pub enum AuthorizationError {
    AccessDenied,
    DatabaseError(sqlx::Error),
}

#[derive(Serialize, Deserialize)]
struct AuthToken {
    version: i32,
    account_id: i64,
    window_character_id: Option<i64>,
}

pub struct CookieSetter(pub String, pub bool, pub Option<String>);
impl<'r> rocket::response::Responder<'r, 'static> for CookieSetter {
    fn respond_to(self, _: &'r rocket::request::Request<'_>) -> rocket::response::Result<'static> {
        // XXX: Secure is set via a parameter in CookieSetter, but we can get this from the App
        let mut response = Response::new();
        let mut cookie = format!(
            "{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2678400",
            COOKIE_NAME, self.0
        );
        if self.1 {
            cookie += "; Secure";
        }
        response.set_header(Header::new("Set-Cookie", cookie));
        if let Some(location) = self.2 {
            response.set_header(Header::new("Location", location));
            response.set_status(rocket::http::Status::SeeOther);
        }
        Ok(response)
    }
}

fn decode_token(token: &str, secret: &[u8]) -> Result<AuthToken, AuthenticationError> {
    let branca = Branca::new(secret).unwrap();
    let payload = match branca.decode(token, 31 * 86400) {
        Err(_) => return Err(AuthenticationError::InvalidToken),
        Ok(p) => p,
    };

    let decoded: AuthToken = match rmp_serde::from_read_ref(&payload) {
        Err(_) => return Err(AuthenticationError::InvalidToken),
        Ok(d) => d,
    };

    if decoded.version != 1 || decoded.account_id <= 0 {
        return Err(AuthenticationError::InvalidToken);
    }

    Ok(decoded)
}

pub fn create_cookie(app: &crate::app::Application, account_id: i64, window_character_id: Option<i64>) -> CookieSetter {
    let mut branca = Branca::new(&app.token_secret).unwrap();

    let token = AuthToken {
        version: 1,
        account_id,
        window_character_id,
    };

    let payload = rmp_serde::to_vec_named(&token).unwrap();
    let encoded = branca.encode(&payload).unwrap();
    CookieSetter(encoded, app.config.esi.url.starts_with("https:"), None)
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for AuthenticatedAccount {
    type Error = AuthenticationError;

    async fn from_request(req: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        let app = req
            .guard::<&rocket::State<crate::app::Application>>()
            .await
            .unwrap();

        let token = match req.cookies().get(COOKIE_NAME) {
            None => {
                return Outcome::Error((Status::Unauthorized, AuthenticationError::MissingCookie))
            }
            Some(t) => match decode_token(t.value(), &app.token_secret) {
                Ok(d) => d,
                Err(e) => return Outcome::Error((Status::Unauthorized, e)),
            },
        };

        // Roles of the logged-in character AND its alts: the account gets the highest
        // of them, so a role sitting on an alt still counts.
        let roles: Vec<String> = match sqlx::query_scalar::<_, String>(
            "SELECT role FROM admin WHERE character_id = ? \
             OR character_id IN (SELECT alt_id FROM alt_character WHERE account_id = ?)",
        )
        .bind(token.account_id)
        .bind(token.account_id)
        .fetch_all(app.get_db())
        .await
        {
            Err(e) => {
                return Outcome::Error((
                    Status::InternalServerError,
                    AuthenticationError::DatabaseError(e),
                ))
            }
            Ok(r) => r,
        };
        let access_level = combine_roles(&roles);

        let access_keys = match ACCESS_LEVELS.get(&access_level) {
            Some(l) => l,
            None => {
                return Outcome::Error((Status::Unauthorized, AuthenticationError::InvalidToken))
            }
        };

        Outcome::Success(AuthenticatedAccount {
            id: token.account_id,
            access: access_keys,
            window_character_id: token.window_character_id,
        })
    }
}

/// Highest FC level found in `roles`, plus guide editing if any of them has it.
/// e.g. ["trainee-advanced", "guide-editor"] -> "trainee-advanced-guides".
fn combine_roles(roles: &[String]) -> String {
    const LEVELS: [&str; 5] = ["trainee", "trainee-advanced", "fc", "fc+", "admin"];

    let mut best: Option<usize> = None;
    let mut guides = false;
    for role in roles {
        let base = match role.strip_suffix("-guides") {
            Some(b) => {
                guides = true;
                b
            }
            None => role.as_str(),
        };
        if base == "guide-editor" {
            guides = true;
            continue;
        }
        if let Some(i) = LEVELS.iter().position(|l| *l == base) {
            if best.map_or(true, |b| i > b) {
                best = Some(i);
            }
        }
    }

    match best {
        Some(i) if LEVELS[i] == "admin" => "admin".to_string(),
        Some(i) if guides => format!("{}-guides", LEVELS[i]),
        Some(i) => LEVELS[i].to_string(),
        None if guides => "guide-editor".to_string(),
        None => "user".to_string(),
    }
}

impl AuthenticatedAccount {
    pub fn require_access(&self, key: &'static str) -> Result<(), AuthorizationError> {
        match self.access.contains(key) {
            true => Ok(()),
            false => Err(AuthorizationError::AccessDenied),
        }
    }
}

fn build_access_levels() -> BTreeMap<String, BTreeSet<String>> {
    fn build_level(
        working: &mut BTreeMap<String, BTreeSet<String>>,
        source: &str,
        dest: &str,
        keys: Vec<&str>,
    ) {
        let mut level = working.get(source).cloned().unwrap();
        for key in keys {
            level.insert(key.to_string());
        }
        working.insert(dest.to_string(), level);
    }

    let mut result = BTreeMap::new();
    result.insert("user".to_string(), BTreeSet::new());

    build_level(
        &mut result,
        "user",
        "trainee",
        vec![
            "fleet-configure",
            "fleet-invite",
            "fleet-view",
            "pilot-view",
            "waitlist-view",
            "waitlist-tag:TRAINEE",
            "fc-uptime-view",
            "waitlist-review",
            "fit-view",
        ],
    );
    build_level(
        &mut result,
        "trainee",
        "trainee-advanced",
        vec!["skill-view", "waitlist-manage", "waitlist-edit", "notes-view"],
    );
    build_level(
        &mut result,
        "trainee-advanced",
        "fc",
        vec![
            "bans-manage",
            "badges-manage",
            "commanders-view",
            "fleet-activity-view",
            "fleet-history-view",
            "fit-history-view",
            "search",
            "skill-history-view",
            "stats-view",
            "waitlist-tag:HQ-FC",
            "notes-add",
            "fleets-view-all",
        ],
    );
    build_level(
        &mut result,
        "fc",
        "fc+",
        vec![
            "commanders-manage",
            "commanders-manage:trainee",
            "commanders-manage:trainee-advanced",
            "commanders-manage:fc",
        ],
    );
    build_level(
        &mut result,
        "fc+",
        "admin",
        vec![
            "commanders-manage:admin",
            "commanders-manage:fc+",
            "commanders-manage:guide-editor",
            "guides-edit",
        ],
    );
    // Guide Editor: can edit guides (text + images) and nothing else.
    build_level(&mut result, "user", "guide-editor", vec!["guides-edit"]);

    // FC roles that can also edit guides ("<role>-guides"), so one person can be
    // an FC and a Guide Editor at the same time. Only admins can hand these out.
    for role in ["trainee", "trainee-advanced", "fc", "fc+"].iter() {
        let dest = format!("{}-guides", role);
        build_level(&mut result, role, &dest, vec!["guides-edit"]);
        result
            .get_mut("admin")
            .unwrap()
            .insert(format!("commanders-manage:{}", dest));
    }

    result
}

pub fn get_access_keys(level: &str) -> Option<&'static BTreeSet<String>> {
    ACCESS_LEVELS.get(level)
}

pub async fn authorize_character(
    db: &crate::DB,
    account: &AuthenticatedAccount,
    character_id: i64,
    permission_override: Option<&str>,
) -> Result<(), AuthorizationError> {
    if account.id == character_id {
        return Ok(());
    }

    if permission_override.is_some() && account.access.contains(permission_override.unwrap()) {
        return Ok(());
    }

    let alt_character = sqlx::query!(
        "SELECT alt_id FROM alt_character WHERE account_id = ? AND alt_id = ?",
        account.id,
        character_id
    )
    .fetch_optional(db)
    .await;

    match alt_character {
        Err(e) => Err(AuthorizationError::DatabaseError(e)),
        Ok(None) => Err(AuthorizationError::AccessDenied),
        Ok(Some(_)) => Ok(()),
    }
}
