use skypeline_shared::{ChannelInfo, ChannelMemberInfo, MessageDto, ReactionDto};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgPool, Row};
use std::collections::HashSet;
use std::str::FromStr;

/// Connects to Neon/Lakebase Postgres (honoring `?sslmode=require` via rustls
/// TLS) and runs idempotent table migrations.
///
/// `database_url` should be the pooled URL used for normal app traffic.
/// `migration_url` should be Neon's direct (non-pooled) URL; when absent we
/// fall back to the pooled URL for compatibility with hosts that inject only
/// `DATABASE_URL`.
pub async fn connect_and_migrate(
    database_url: &str,
    migration_url: Option<&str>,
) -> Result<PgPool, sqlx::Error> {
    let opts = PgConnectOptions::from_str(database_url)?;
    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect_with(opts)
        .await?;

    let ddl_url = migration_url
        .filter(|url| !url.is_empty())
        .unwrap_or(database_url);
    let ddl_opts = PgConnectOptions::from_str(ddl_url)?;
    let migration_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(ddl_opts)
        .await?;
    run_migrations(&migration_pool).await?;
    migration_pool.close().await;

    Ok(pool)
}

async fn run_migrations(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS users (
            id            BIGSERIAL PRIMARY KEY,
            email         VARCHAR(255) NOT NULL UNIQUE,
            username      VARCHAR(64)  NOT NULL,
            password_hash VARCHAR(255) NOT NULL,
            created_at    TIMESTAMPTZ  NOT NULL DEFAULT NOW()
        )
        "#,
    )
    .execute(pool)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS channels (
            id         BIGSERIAL PRIMARY KEY,
            name       VARCHAR(128) NOT NULL UNIQUE,
            kind       VARCHAR(16)  NOT NULL DEFAULT 'text',
            created_at TIMESTAMPTZ  NOT NULL DEFAULT NOW()
        )
        "#,
    )
    .execute(pool)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS messages (
            id         BIGSERIAL PRIMARY KEY,
            channel_id BIGINT      NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
            user_id    BIGINT      NOT NULL REFERENCES users(id)    ON DELETE CASCADE,
            username   VARCHAR(64) NOT NULL,
            content    TEXT        NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Neon Auth owns the user identity. This links the stable Neon user UUID
    // to Skypeline's integer primary keys (used by messages and DM channels).
    sqlx::query("ALTER TABLE users ADD COLUMN IF NOT EXISTS neon_auth_user_id TEXT")
        .execute(pool)
        .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_users_neon_auth_user_id
         ON users (neon_auth_user_id) WHERE neon_auth_user_id IS NOT NULL",
    )
    .execute(pool)
    .await?;

    // Avatars are stored as normalized 128x128 JPEG bytes in the users row.
    for column in [
        "ALTER TABLE users ADD COLUMN IF NOT EXISTS avatar_data BYTEA",
        "ALTER TABLE users ADD COLUMN IF NOT EXISTS avatar_mime TEXT",
        "ALTER TABLE users ADD COLUMN IF NOT EXISTS avatar_hash TEXT",
        // When set, the avatar lives on the external image host and only the URL
        // stays in Postgres.
        "ALTER TABLE users ADD COLUMN IF NOT EXISTS avatar_url TEXT",
    ] {
        sqlx::query(column).execute(pool).await?;
    }

    // Chat images are hosted externally; the database stores only the returned
    // URLs plus dimensions so the 8 GB Postgres allowance is not consumed by
    // binary image data.
    for column in [
        "ALTER TABLE messages ADD COLUMN IF NOT EXISTS image_url TEXT",
        "ALTER TABLE messages ADD COLUMN IF NOT EXISTS image_thumb_url TEXT",
        "ALTER TABLE messages ADD COLUMN IF NOT EXISTS image_w INTEGER",
        "ALTER TABLE messages ADD COLUMN IF NOT EXISTS image_h INTEGER",
    ] {
        sqlx::query(column).execute(pool).await?;
    }

    // A row is created by `POST /api/images` and claimed exactly once when the
    // author sends the message that references it.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS image_uploads (
            id          TEXT PRIMARY KEY,
            user_id     BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            url         TEXT NOT NULL,
            thumb_url   TEXT NOT NULL,
            width       INTEGER NOT NULL,
            height      INTEGER NOT NULL,
            claimed_at  TIMESTAMPTZ,
            message_id  BIGINT REFERENCES messages(id) ON DELETE SET NULL,
            created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )
        "#,
    )
    .execute(pool)
    .await?;

    for col in [
        "ALTER TABLE image_uploads ADD COLUMN IF NOT EXISTS mime TEXT",
        "ALTER TABLE image_uploads ADD COLUMN IF NOT EXISTS data BYTEA",
    ] {
        sqlx::query(col).execute(pool).await?;
    }

    // Friendships are directional rows; accepting inserts the reciprocal row so
    // "accepted" is always symmetric and cheap to look up.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS friendships (
            id         BIGSERIAL PRIMARY KEY,
            user_id    BIGINT      NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            friend_id  BIGINT      NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            status     VARCHAR(16) NOT NULL CHECK (status IN ('pending', 'accepted')),
            created_at TIMESTAMPTZ DEFAULT NOW(),
            updated_at TIMESTAMPTZ DEFAULT NOW(),
            UNIQUE (user_id, friend_id),
            CHECK (user_id <> friend_id)
        )
        "#,
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_friendships_user_id ON friendships (user_id, status)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_friendships_friend_id ON friendships (friend_id, status)",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS channel_members (
            channel_id BIGINT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
            user_id    BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            joined_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            PRIMARY KEY (channel_id, user_id)
        )
        "#,
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_channel_members_user_id ON channel_members (user_id, channel_id)",
    )
    .execute(pool)
    .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_messages_channel_id ON messages (channel_id, id)")
        .execute(pool)
        .await?;

    sqlx::query("ALTER TABLE messages ADD COLUMN IF NOT EXISTS edited_at TIMESTAMPTZ")
        .execute(pool)
        .await?;
    sqlx::query("ALTER TABLE messages ADD COLUMN IF NOT EXISTS reply_to_id BIGINT")
        .execute(pool)
        .await?;
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS message_reactions (
            message_id BIGINT      NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
            user_id    BIGINT      NOT NULL REFERENCES users(id)    ON DELETE CASCADE,
            emoji      VARCHAR(32) NOT NULL,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            PRIMARY KEY (message_id, user_id, emoji)
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Allow multiple group chats to share a display name while keeping DM keys unique.
    sqlx::query("ALTER TABLE channels DROP CONSTRAINT IF EXISTS channels_name_key")
        .execute(pool)
        .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_channels_dm_name_unique
         ON channels (name) WHERE kind = 'dm'",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS user_trusted_ips (
            user_id    BIGINT      NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            ip_hash    VARCHAR(64) NOT NULL,
            first_seen TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            last_seen  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            PRIMARY KEY (user_id, ip_hash)
        )
        "#,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Records a keyed IP hash for `user_id`. Returns `Ok(true)` if this is a brand-new
/// IP address for an account that already had at least one previously trusted IP.
pub async fn record_trusted_ip(
    pool: &PgPool,
    user_id: i64,
    ip_hash: &str,
) -> Result<bool, sqlx::Error> {
    let existing_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM user_trusted_ips WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await?;
    let already_known: Option<i64> = sqlx::query_scalar(
        "SELECT 1::bigint FROM user_trusted_ips WHERE user_id = $1 AND ip_hash = $2",
    )
    .bind(user_id)
    .bind(ip_hash)
    .fetch_optional(pool)
    .await?;

    sqlx::query(
        "INSERT INTO user_trusted_ips (user_id, ip_hash)
         VALUES ($1, $2)
         ON CONFLICT (user_id, ip_hash) DO UPDATE SET last_seen = NOW()",
    )
    .bind(user_id)
    .bind(ip_hash)
    .execute(pool)
    .await?;

    Ok(existing_count > 0 && already_known.is_none())
}

pub struct UserRow {
    pub id: i64,
    pub email: String,
    pub username: String,
}

pub async fn find_user_by_email(
    pool: &PgPool,
    email: &str,
) -> Result<Option<UserRow>, sqlx::Error> {
    let row = sqlx::query("SELECT id, email, username FROM users WHERE email = $1")
        .bind(email)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|r| UserRow {
        id: r.get("id"),
        email: r.get("email"),
        username: r.get("username"),
    }))
}

/// Placeholder stored in the legacy column now that passwords live in Neon Auth.
const NEON_PASSWORD_PLACEHOLDER: &str = "managed-by-neon-auth";

pub async fn find_user_by_neon_id(
    pool: &PgPool,
    neon_auth_user_id: &str,
) -> Result<Option<UserRow>, sqlx::Error> {
    let row = sqlx::query("SELECT id, email, username FROM users WHERE neon_auth_user_id = $1")
        .bind(neon_auth_user_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|r| UserRow {
        id: r.get("id"),
        email: r.get("email"),
        username: r.get("username"),
    }))
}

/// Creates the local projection of a Neon Auth user. Returns the existing row
/// when the same Neon identity was already provisioned (e.g. a retried request).
pub async fn create_neon_user(
    pool: &PgPool,
    neon_auth_user_id: &str,
    email: &str,
    username: &str,
) -> Result<UserRow, sqlx::Error> {
    if let Some(user) = find_user_by_neon_id(pool, neon_auth_user_id).await? {
        if user.email.eq_ignore_ascii_case(email) {
            return Ok(user);
        }
    }

    let row = sqlx::query(
        "INSERT INTO users (email, username, password_hash, neon_auth_user_id)
         VALUES ($1, $2, $3, $4)
         RETURNING id, email, username",
    )
    .bind(email)
    .bind(username)
    .bind(NEON_PASSWORD_PLACEHOLDER)
    .bind(neon_auth_user_id)
    .fetch_one(pool)
    .await?;

    Ok(UserRow {
        id: row.get("id"),
        email: row.get("email"),
        username: row.get("username"),
    })
}

/// Links a verified Neon Auth identity to a legacy row with the same email.
pub async fn link_neon_user(
    pool: &PgPool,
    user_id: i64,
    neon_auth_user_id: &str,
) -> Result<Option<UserRow>, sqlx::Error> {
    let row = sqlx::query(
        "UPDATE users SET neon_auth_user_id = $1
         WHERE id = $2 AND (neon_auth_user_id IS NULL OR neon_auth_user_id = $1)
         RETURNING id, email, username",
    )
    .bind(neon_auth_user_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| UserRow {
        id: r.get("id"),
        email: r.get("email"),
        username: r.get("username"),
    }))
}

pub async fn find_username(pool: &PgPool, user_id: i64) -> Result<Option<String>, sqlx::Error> {
    let row = sqlx::query("SELECT username FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|r| r.get("username")))
}

pub async fn avatar_hash_for_user(
    pool: &PgPool,
    user_id: i64,
) -> Result<Option<String>, sqlx::Error> {
    let row = sqlx::query("SELECT avatar_hash FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(|r| r.get("avatar_hash")))
}

/// Accepted friend ids in both directions (the reciprocal row is stored too).
pub async fn accepted_friend_ids(pool: &PgPool, user_id: i64) -> Result<Vec<i64>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT CASE WHEN user_id = $1 THEN friend_id ELSE user_id END AS other_id
         FROM friendships
         WHERE status = 'accepted' AND (user_id = $1 OR friend_id = $1)",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("other_id")).collect())
}

pub async fn are_friends(pool: &PgPool, a: i64, b: i64) -> Result<bool, sqlx::Error> {
    let row = sqlx::query(
        "SELECT EXISTS (
            SELECT 1 FROM friendships
            WHERE status = 'accepted'
              AND ((user_id = $1 AND friend_id = $2) OR (user_id = $2 AND friend_id = $1))
         ) AS friends",
    )
    .bind(a)
    .bind(b)
    .fetch_one(pool)
    .await?;
    Ok(row.get("friends"))
}

pub struct ChannelRow {
    pub id: i64,
    pub name: String,
    pub kind: String,
}

pub async fn get_channel(
    pool: &PgPool,
    channel_id: i64,
) -> Result<Option<ChannelRow>, sqlx::Error> {
    let row = sqlx::query("SELECT id, name, kind FROM channels WHERE id = $1")
        .bind(channel_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|r| ChannelRow {
        id: r.get("id"),
        name: r.get("name"),
        kind: r.get("kind"),
    }))
}

/// DM channels are named `dm:<low_id>:<high_id>`.
pub fn dm_channel_name(a: i64, b: i64) -> String {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    format!("dm:{lo}:{hi}")
}

pub fn dm_members(name: &str) -> Option<(i64, i64)> {
    let rest = name.strip_prefix("dm:")?;
    let (a, b) = rest.split_once(':')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

pub async fn get_or_create_dm(pool: &PgPool, a: i64, b: i64) -> Result<i64, sqlx::Error> {
    let row = sqlx::query(
        "INSERT INTO channels (name, kind) VALUES ($1, 'dm')
         ON CONFLICT (name) WHERE kind = 'dm' DO UPDATE SET kind = EXCLUDED.kind
         RETURNING id",
    )
    .bind(dm_channel_name(a, b))
    .fetch_one(pool)
    .await?;
    let id: i64 = row.get("id");
    for uid in [a, b] {
        sqlx::query(
            "INSERT INTO channel_members (channel_id, user_id) VALUES ($1, $2)
             ON CONFLICT (channel_id, user_id) DO NOTHING",
        )
        .bind(id)
        .bind(uid)
        .execute(pool)
        .await?;
    }
    Ok(id)
}

pub async fn is_channel_member(
    pool: &PgPool,
    channel_id: i64,
    user_id: i64,
) -> Result<bool, sqlx::Error> {
    let row = sqlx::query(
        "SELECT EXISTS(
            SELECT 1 FROM channel_members WHERE channel_id = $1 AND user_id = $2
         ) AS is_member",
    )
    .bind(channel_id)
    .bind(user_id)
    .fetch_one(pool)
    .await?;
    Ok(row.get("is_member"))
}

pub async fn channel_member_ids(pool: &PgPool, channel_id: i64) -> Result<Vec<i64>, sqlx::Error> {
    let rows = sqlx::query("SELECT user_id FROM channel_members WHERE channel_id = $1")
        .bind(channel_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|r| r.get("user_id")).collect())
}

pub async fn channel_members(
    pool: &PgPool,
    channel_id: i64,
) -> Result<Vec<ChannelMemberInfo>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT u.id, u.username, u.avatar_hash
         FROM channel_members m
         JOIN users u ON u.id = m.user_id
         WHERE m.channel_id = $1
         ORDER BY u.username ASC",
    )
    .bind(channel_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| ChannelMemberInfo {
            user_id: r.get("id"),
            username: r.get("username"),
            avatar_hash: r.get("avatar_hash"),
        })
        .collect())
}

pub async fn create_group(
    pool: &PgPool,
    creator_id: i64,
    name: &str,
    member_ids: &[i64],
) -> Result<i64, sqlx::Error> {
    let row = sqlx::query("INSERT INTO channels (name, kind) VALUES ($1, 'group') RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await?;
    let id: i64 = row.get("id");
    let mut ids: Vec<i64> = member_ids.to_vec();
    if !ids.contains(&creator_id) {
        ids.push(creator_id);
    }
    ids.sort_unstable();
    ids.dedup();
    for uid in ids {
        sqlx::query(
            "INSERT INTO channel_members (channel_id, user_id) VALUES ($1, $2)
             ON CONFLICT (channel_id, user_id) DO NOTHING",
        )
        .bind(id)
        .bind(uid)
        .execute(pool)
        .await?;
    }
    Ok(id)
}

pub async fn add_group_member(
    pool: &PgPool,
    channel_id: i64,
    user_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO channel_members (channel_id, user_id) VALUES ($1, $2)
         ON CONFLICT (channel_id, user_id) DO NOTHING",
    )
    .bind(channel_id)
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Lists DM and group channels visible to this user, batching member and peer
/// username lookups to avoid N+1 database round-trips.
pub async fn list_channels_for_user(
    pool: &PgPool,
    user_id: i64,
) -> Result<Vec<ChannelInfo>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT c.id, c.name, c.kind
         FROM channels c
         WHERE c.kind = 'group' AND EXISTS (
             SELECT 1 FROM channel_members m WHERE m.channel_id = c.id AND m.user_id = $1
         )
         OR c.kind = 'dm' AND (
             c.name = $2 OR c.name LIKE $3 OR c.name LIKE $4
         )
         ORDER BY c.id ASC",
    )
    .bind(user_id)
    .bind(dm_channel_name(user_id, user_id))
    .bind(format!("dm:{user_id}:%"))
    .bind(format!("dm:%:{user_id}"))
    .fetch_all(pool)
    .await?;

    let friends: HashSet<i64> = accepted_friend_ids(pool, user_id)
        .await?
        .into_iter()
        .collect();

    struct PendingChannel {
        id: i64,
        name: String,
        kind: String,
        peer_user_id: Option<i64>,
    }

    let mut pending = Vec::new();
    let mut channel_ids = Vec::new();
    let mut peer_ids = Vec::new();

    for r in rows {
        let id: i64 = r.get("id");
        let name: String = r.get("name");
        let kind: String = r.get("kind");
        if kind == "dm" {
            let Some((lo, hi)) = dm_members(&name) else {
                continue;
            };
            if lo != user_id && hi != user_id {
                continue;
            }
            let peer = if lo == user_id { hi } else { lo };
            if !friends.contains(&peer) {
                continue;
            }
            peer_ids.push(peer);
            channel_ids.push(id);
            pending.push(PendingChannel {
                id,
                name,
                kind,
                peer_user_id: Some(peer),
            });
        } else if kind == "group" {
            channel_ids.push(id);
            pending.push(PendingChannel {
                id,
                name,
                kind,
                peer_user_id: None,
            });
        }
    }

    if pending.is_empty() {
        return Ok(Vec::new());
    }

    let member_rows = sqlx::query(
        "SELECT m.channel_id, u.id AS user_id, u.username, u.avatar_hash
         FROM channel_members m
         JOIN users u ON u.id = m.user_id
         WHERE m.channel_id = ANY($1)
         ORDER BY lower(u.username) ASC",
    )
    .bind(&channel_ids)
    .fetch_all(pool)
    .await?;

    let mut members_by_channel: std::collections::HashMap<i64, Vec<ChannelMemberInfo>> =
        std::collections::HashMap::new();
    for r in member_rows {
        let cid: i64 = r.get("channel_id");
        members_by_channel
            .entry(cid)
            .or_default()
            .push(ChannelMemberInfo {
                user_id: r.get("user_id"),
                username: r.get("username"),
                avatar_hash: r.get("avatar_hash"),
            });
    }

    let mut peer_names: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
    if !peer_ids.is_empty() {
        peer_ids.sort_unstable();
        peer_ids.dedup();
        let peer_rows = sqlx::query("SELECT id, username FROM users WHERE id = ANY($1)")
            .bind(&peer_ids)
            .fetch_all(pool)
            .await?;
        for r in peer_rows {
            peer_names.insert(r.get("id"), r.get("username"));
        }
    }

    let out = pending
        .into_iter()
        .map(|p| {
            let name = if let Some(peer) = p.peer_user_id {
                peer_names
                    .get(&peer)
                    .cloned()
                    .unwrap_or_else(|| format!("User {peer}"))
            } else {
                p.name
            };
            let members = members_by_channel.remove(&p.id).unwrap_or_default();
            ChannelInfo {
                id: p.id,
                name,
                kind: p.kind,
                peer_user_id: p.peer_user_id,
                members,
            }
        })
        .collect();
    Ok(out)
}

/// Image metadata attached to a message. Only URLs and dimensions are persisted.
#[derive(Clone, Debug)]
pub struct ImageRef {
    pub url: String,
    pub thumb_url: String,
    pub width: i32,
    pub height: i32,
}

pub async fn insert_message(
    pool: &PgPool,
    channel_id: i64,
    user_id: i64,
    username: &str,
    content: &str,
    reply_to_id: Option<i64>,
    image: Option<&ImageRef>,
) -> Result<MessageDto, sqlx::Error> {
    // Only allow reply_to_id when the target message belongs to the same channel,
    // preventing cross-channel message existence probing/references.
    let validated_reply_to_id = if let Some(rid) = reply_to_id {
        let same_channel: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE id = $1 AND channel_id = $2)",
        )
        .bind(rid)
        .bind(channel_id)
        .fetch_one(pool)
        .await?;
        if same_channel {
            Some(rid)
        } else {
            None
        }
    } else {
        None
    };

    let row = sqlx::query(
        "INSERT INTO messages
            (channel_id, user_id, username, content, reply_to_id,
             image_url, image_thumb_url, image_w, image_h)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         RETURNING id, EXTRACT(EPOCH FROM created_at)::BIGINT AS created_at",
    )
    .bind(channel_id)
    .bind(user_id)
    .bind(username)
    .bind(content)
    .bind(validated_reply_to_id)
    .bind(image.map(|i| i.url.as_str()))
    .bind(image.map(|i| i.thumb_url.as_str()))
    .bind(image.map(|i| i.width))
    .bind(image.map(|i| i.height))
    .fetch_one(pool)
    .await?;

    Ok(MessageDto {
        id: row.get("id"),
        channel_id,
        user_id,
        username: username.to_string(),
        content: content.to_string(),
        created_at: row.get("created_at"),
        edited_at: None,
        reply_to_id: validated_reply_to_id,
        reactions: Vec::new(),
        image_url: image.map(|i| i.url.clone()),
        image_thumb_url: image.map(|i| i.thumb_url.clone()),
        image_w: image.map(|i| i.width),
        image_h: image.map(|i| i.height),
    })
}

pub async fn list_messages(
    pool: &PgPool,
    channel_id: i64,
    before_id: Option<i64>,
    limit: i64,
) -> Result<Vec<MessageDto>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, channel_id, user_id, username, content,
                EXTRACT(EPOCH FROM created_at)::BIGINT AS created_at,
                EXTRACT(EPOCH FROM edited_at)::BIGINT AS edited_at,
                reply_to_id, image_url, image_thumb_url, image_w, image_h
         FROM messages
         WHERE channel_id = $1
           AND ($2::BIGINT IS NULL OR id < $2)
         ORDER BY id DESC
         LIMIT $3",
    )
    .bind(channel_id)
    .bind(before_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;

    let mut msgs: Vec<MessageDto> = rows
        .into_iter()
        .map(|r| MessageDto {
            id: r.get("id"),
            channel_id: r.get("channel_id"),
            user_id: r.get("user_id"),
            username: r.get("username"),
            content: r.get("content"),
            created_at: r.get("created_at"),
            edited_at: r.get("edited_at"),
            reply_to_id: r.get("reply_to_id"),
            reactions: Vec::new(),
            image_url: r.get("image_url"),
            image_thumb_url: r.get("image_thumb_url"),
            image_w: r.get("image_w"),
            image_h: r.get("image_h"),
        })
        .collect();
    msgs.reverse();

    if !msgs.is_empty() {
        let msg_ids: Vec<i64> = msgs.iter().map(|m| m.id).collect();
        let react_rows = sqlx::query(
            "SELECT message_id, emoji, user_id
             FROM message_reactions
             WHERE message_id = ANY($1)
             ORDER BY created_at ASC",
        )
        .bind(&msg_ids)
        .fetch_all(pool)
        .await?;

        let mut by_msg: std::collections::HashMap<i64, Vec<ReactionDto>> =
            std::collections::HashMap::new();
        for r in react_rows {
            let mid: i64 = r.get("message_id");
            let emoji: String = r.get("emoji");
            let uid: i64 = r.get("user_id");
            let list = by_msg.entry(mid).or_default();
            if let Some(existing) = list.iter_mut().find(|item| item.emoji == emoji) {
                existing.user_ids.push(uid);
            } else {
                list.push(ReactionDto {
                    emoji,
                    user_ids: vec![uid],
                });
            }
        }
        for m in &mut msgs {
            if let Some(list) = by_msg.remove(&m.id) {
                m.reactions = list;
            }
        }
    }
    Ok(msgs)
}

/// Toggles a reaction for `(message_id, user_id, emoji)`. Returns `true` if added,
/// `false` if removed, or `None` when `message_id` does not belong to `channel_id`
/// (prevents reacting to messages in channels the caller is not a member of).
pub async fn toggle_reaction(
    pool: &PgPool,
    message_id: i64,
    channel_id: i64,
    user_id: i64,
    emoji: &str,
) -> Result<Option<bool>, sqlx::Error> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE id = $1 AND channel_id = $2)",
    )
    .bind(message_id)
    .bind(channel_id)
    .fetch_one(pool)
    .await?;
    if !exists {
        return Ok(None);
    }

    let deleted = sqlx::query(
        "DELETE FROM message_reactions
         WHERE message_id = $1 AND user_id = $2 AND emoji = $3",
    )
    .bind(message_id)
    .bind(user_id)
    .bind(emoji)
    .execute(pool)
    .await?
    .rows_affected();

    if deleted > 0 {
        return Ok(Some(false));
    }

    sqlx::query(
        "INSERT INTO message_reactions (message_id, user_id, emoji)
         VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
    )
    .bind(message_id)
    .bind(user_id)
    .bind(emoji)
    .execute(pool)
    .await?;
    Ok(Some(true))
}

/// Records an image that was accepted by the external host so the author can
/// reference it when sending a message. Only URLs/dimensions are stored.
pub async fn insert_image_upload(
    pool: &PgPool,
    id: &str,
    user_id: i64,
    image: &ImageRef,
    stored_blob: Option<(&str, &[u8])>,
) -> Result<(), sqlx::Error> {
    let (mime, data) = match stored_blob {
        Some((m, b)) => (Some(m), Some(b)),
        None => (None, None),
    };
    sqlx::query(
        "INSERT INTO image_uploads (id, user_id, url, thumb_url, width, height, mime, data)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(user_id)
    .bind(&image.url)
    .bind(&image.thumb_url)
    .bind(image.width)
    .bind(image.height)
    .bind(mime)
    .bind(data)
    .execute(pool)
    .await?;
    Ok(())
}

/// Fetches a DB-hosted chat image along with its uploader and bound channel id.
pub async fn get_image_blob(
    pool: &PgPool,
    id: &str,
) -> Result<Option<(i64, Option<i64>, String, Vec<u8>)>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT iu.user_id, m.channel_id, iu.mime, iu.data
         FROM image_uploads iu
         LEFT JOIN messages m ON m.id = iu.message_id
         WHERE iu.id = $1 AND iu.data IS NOT NULL AND iu.mime IS NOT NULL",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| {
        (
            r.get("user_id"),
            r.try_get("channel_id").ok().flatten(),
            r.get("mime"),
            r.get("data"),
        )
    }))
}

/// Returns an unclaimed upload owned by `user_id`, if it is still usable.
pub async fn take_image_upload(
    pool: &PgPool,
    user_id: i64,
    id: &str,
) -> Result<Option<ImageRef>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT url, thumb_url, width, height
         FROM image_uploads
         WHERE id = $1 AND user_id = $2 AND claimed_at IS NULL",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| ImageRef {
        url: r.get("url"),
        thumb_url: r.get("thumb_url"),
        width: r.get("width"),
        height: r.get("height"),
    }))
}

pub async fn mark_image_upload_used(
    pool: &PgPool,
    id: &str,
    message_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE image_uploads
         SET claimed_at = NOW(), message_id = $2
         WHERE id = $1 AND claimed_at IS NULL",
    )
    .bind(id)
    .bind(message_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// True when both users belong to at least one common channel (DM or group).
pub async fn share_channel(pool: &PgPool, a: i64, b: i64) -> Result<bool, sqlx::Error> {    let row = sqlx::query(
        "SELECT EXISTS(
            SELECT 1 FROM channel_members m1
            JOIN channel_members m2 ON m1.channel_id = m2.channel_id
            WHERE m1.user_id = $1 AND m2.user_id = $2
         ) AS shared",
    )
    .bind(a)
    .bind(b)
    .fetch_one(pool)
    .await?;
    Ok(row.get("shared"))
}

/// Edits a message owned by `user_id`, returning `(channel_id, edited_at)` on success.
pub async fn edit_message(
    pool: &PgPool,
    message_id: i64,
    user_id: i64,
    content: &str,
) -> Result<Option<(i64, i64)>, sqlx::Error> {
    let row = sqlx::query(
        "UPDATE messages
         SET content = $3, edited_at = NOW()
         WHERE id = $1 AND user_id = $2
         RETURNING channel_id, EXTRACT(EPOCH FROM edited_at)::BIGINT AS edited_at",
    )
    .bind(message_id)
    .bind(user_id)
    .bind(content)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|r| (r.get("channel_id"), r.get("edited_at"))))
}

/// Deletes a message owned by `user_id`, returning `channel_id` on success.
pub async fn delete_message(
    pool: &PgPool,
    message_id: i64,
    user_id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    let row = sqlx::query(
        "DELETE FROM messages
         WHERE id = $1 AND user_id = $2
         RETURNING channel_id",
    )
    .bind(message_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|r| r.get("channel_id")))
}

/// Keeps Neon Postgres storage compact by pruning old/excess messages and
/// expired Neon Auth verification/session rows.
pub async fn prune_storage(
    pool: &PgPool,
    max_per_channel: i64,
    retention_days: i64,
) -> Result<(u64, u64), sqlx::Error> {
    let del_old = sqlx::query(
        "DELETE FROM messages
         WHERE created_at < NOW() - ($1::BIGINT * INTERVAL '1 day')",
    )
    .bind(retention_days.max(1))
    .execute(pool)
    .await?
    .rows_affected();

    let del_excess = sqlx::query(
        "WITH ranked AS (
             SELECT id,
                    ROW_NUMBER() OVER (PARTITION BY channel_id ORDER BY id DESC) AS rn
             FROM messages
         )
         DELETE FROM messages
         WHERE id IN (SELECT id FROM ranked WHERE rn > $1)",
    )
    .bind(max_per_channel.max(50))
    .execute(pool)
    .await?
    .rows_affected();

    // Remove orphaned / unclaimed upload blobs so Postgres stays compact.
    let _ = sqlx::query(
        "DELETE FROM image_uploads
         WHERE (claimed_at IS NOT NULL AND message_id IS NULL)
            OR (claimed_at IS NULL AND created_at < NOW() - INTERVAL '1 day')",
    )
    .execute(pool)
    .await;

    // Best-effort cleanup of expired Neon Auth rows (ignore if schema absent).
    let mut auth_cleaned = 0u64;
    if let Ok(r) = sqlx::query(r#"DELETE FROM neon_auth.verification WHERE "expiresAt" < NOW()"#)
        .execute(pool)
        .await
    {
        auth_cleaned += r.rows_affected();
    }
    if let Ok(r) = sqlx::query(r#"DELETE FROM neon_auth.session WHERE "expiresAt" < NOW()"#)
        .execute(pool)
        .await
    {
        auth_cleaned += r.rows_affected();
    }

    Ok((del_old + del_excess, auth_cleaned))
}

/// Permanently deletes a user's account and all associated personal data
/// (messages, reactions, friendships, group memberships, trusted IPs, DM channels,
/// avatar bytes, and best-effort Neon Auth identity rows).
pub async fn delete_user_account(pool: &PgPool, user_id: i64) -> Result<Vec<i64>, sqlx::Error> {
    let friends = accepted_friend_ids(pool, user_id).await.unwrap_or_default();

    // Remove any DM channels belonging to this user.
    let dm_rows = sqlx::query("SELECT id, name FROM channels WHERE kind = 'dm'")
        .fetch_all(pool)
        .await?;
    for row in dm_rows {
        let ch_id: i64 = row.get("id");
        let name: String = row.get("name");
        if let Some((a, b)) = dm_members(&name) {
            if a == user_id || b == user_id {
                let _ = sqlx::query("DELETE FROM channels WHERE id = $1")
                    .bind(ch_id)
                    .execute(pool)
                    .await;
            }
        }
    }

    // Delete the user row (cascades messages, reactions, friendships, channel_members, user_trusted_ips).
    let deleted = sqlx::query(
        "DELETE FROM users WHERE id = $1 RETURNING email, neon_auth_user_id",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    if let Some(row) = deleted {
        let email: String = row.get("email");
        let neon_id: Option<String> = row.try_get("neon_auth_user_id").ok().flatten();
        // Best-effort cleanup in Neon Auth schema if present.
        if let Some(nid) = neon_id {
            let _ = sqlx::query(r#"DELETE FROM neon_auth.session WHERE "userId" = $1"#)
                .bind(&nid)
                .execute(pool)
                .await;
            let _ = sqlx::query(r#"DELETE FROM neon_auth.account WHERE "userId" = $1"#)
                .bind(&nid)
                .execute(pool)
                .await;
            let _ = sqlx::query(r#"DELETE FROM neon_auth."user" WHERE id = $1"#)
                .bind(&nid)
                .execute(pool)
                .await;
        }
        let _ = sqlx::query(r#"DELETE FROM neon_auth."user" WHERE LOWER(email) = LOWER($1)"#)
            .bind(&email)
            .execute(pool)
            .await;
    }

    Ok(friends)
}

pub async fn user_exists(pool: &PgPool, user_id: i64) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = $1)")
        .bind(user_id)
        .fetch_one(pool)
        .await
}

pub async fn username_taken(pool: &PgPool, username: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE lower(username) = lower($1))")
        .bind(username)
        .fetch_one(pool)
        .await
}
