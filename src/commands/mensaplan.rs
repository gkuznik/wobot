use std::collections::HashMap;
use std::sync::{LazyLock, OnceLock, RwLock};
use std::time::{Duration, Instant};

use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImage};
use itertools::Itertools;
use mini_moka::sync::Cache;
use poise::futures_util::future::try_join_all;
use poise::serenity_prelude::json::json;
use poise::serenity_prelude::{CreateAttachment, GuildId, UserId};
use poise::{ChoiceParameter, CreateReply};
use reqwest::{Method, Response};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::commands::utils::{get_avatar_url, load_avatar};
use crate::constants::{HTTP_CLIENT, ONE_DAY, ONE_HOUR};
use crate::{Context, UserError};

const MENSA_PLAN_API: &str = "https://mensa.gabriels.cloud/api";

const DEFAULT_DISAPPEAR_TIME: Duration = ONE_HOUR;
const MAX_DISAPPEAR_TIME: Duration = ONE_DAY;

const MIN_X: char = 'A';
const MAX_X: char = 'J';
const MIN_Y: u8 = 1;
const MAX_Y: u8 = 10;
const X_SCALE: f32 = (MAX_X as u8 - MIN_X as u8 + 1) as f32;
const Y_SCALE: f32 = (MAX_Y - MIN_Y + 1) as f32;
const X_OFFSET: u32 = 80;
const Y_OFFSET: u32 = 24;
const SCALING: u32 = 106;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, poise::ChoiceParameter)]
pub(crate) enum Canteen {
    #[default]
    #[name = "Mensa Garching (OG)"]
    #[name = "OG"]
    #[name = "mensa-garching"]
    MensaGarching,
    #[name = "StuBistro Garching (EG)"]
    #[name = "EG"]
    #[name = "stucafe-garching"]
    StuBistroGarching,
}

impl Canteen {
    const ALL: [Self; 2] = [Self::MensaGarching, Self::StuBistroGarching];

    fn api_id(self) -> &'static str {
        match self {
            Self::MensaGarching => "mensa-garching",
            Self::StuBistroGarching => "stucafe-garching",
        }
    }

    fn from_api_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.api_id() == id)
    }

    fn filename(self) -> String {
        format!("{}.png", self.api_id())
    }

    fn base_image(self) -> &'static DynamicImage {
        static BASE_IMAGES: [OnceLock<DynamicImage>; 2] = [const { OnceLock::new() }; 2];
        BASE_IMAGES[self as usize].get_or_init(|| {
            let path = format!("assets/mensaplan/{}", self.filename());
            info!("Loading mensa plan image from {path}");
            image::open(&path).unwrap_or_else(|e| panic!("Failed to load {path}: {e}"))
        })
    }
}

#[derive(Deserialize)]
struct ApiId {
    id: u32,
}

#[derive(Deserialize)]
struct MPPosition {
    id: u32,
    avatar: String,
    x: f32,
    y: f32,
    canteen: Option<String>,
}

impl MPPosition {
    fn canteen(&self) -> Option<Canteen> {
        self.canteen
            .as_deref()
            .map_or(Some(Canteen::default()), Canteen::from_api_id)
    }
}

struct LocalPosition {
    x: u8,
    y: u8,
    canteen: Canteen,
    expires: Instant,
}

type GroupedAvatars = HashMap<(Canteen, (u8, u8)), Vec<DynamicImage>>;

static API_USER_CACHE: LazyLock<Cache<UserId, u32>> = LazyLock::new(|| Cache::new(100));
static API_GROUP_CACHE: LazyLock<Cache<GuildId, u32>> = LazyLock::new(|| Cache::new(10));
static LOCAL_POSITIONS: LazyLock<RwLock<HashMap<UserId, LocalPosition>>> =
    LazyLock::new(Default::default);

fn auth_id(user_id: UserId) -> String {
    format!("oauth2|discord|{user_id}")
}

fn has_api_token(ctx: Context<'_>) -> bool {
    !ctx.data().mensaplan_token.is_empty()
}

async fn api_send(ctx: Context<'_>, method: Method, path: &str) -> reqwest::Result<Response> {
    HTTP_CLIENT
        .request(method, format!("{MENSA_PLAN_API}{path}"))
        .bearer_auth(&ctx.data().mensaplan_token)
        .send()
        .await?
        .error_for_status()
}

async fn api_post(
    ctx: Context<'_>,
    path: &str,
    body: &impl Serialize,
) -> reqwest::Result<Response> {
    HTTP_CLIENT
        .post(format!("{MENSA_PLAN_API}{path}"))
        .bearer_auth(&ctx.data().mensaplan_token)
        .json(body)
        .send()
        .await?
        .error_for_status()
}

#[poise::command(slash_command, prefix_command, subcommands("add", "delete", "show"))]
pub(crate) async fn mp(_: Context<'_>) -> anyhow::Result<()> {
    Ok(())
}

/// mark your position in the mensa
#[poise::command(slash_command, prefix_command)]
pub(crate) async fn add(
    ctx: Context<'_>,
    #[description = "a Letter and a Number"] position: String,
    #[description = "Canteen / floor, default Mensa Garching (OG)"] canteen: Option<Canteen>,
    #[description = "Time until your position disappears, default 1 hour, max one day"]
    expires: Option<String>,
    #[description = "Visible to all users, not only this server, default false. Always on in DMs!"]
    public: Option<bool>,
) -> anyhow::Result<()> {
    ctx.defer().await?;

    let (letter, number) = parse_position(&position)?;
    let canteen = canteen.unwrap_or_default();
    let duration = match expires {
        Some(x) => parse_duration::parse(&x)?.min(MAX_DISAPPEAR_TIME),
        None => DEFAULT_DISAPPEAR_TIME,
    };

    let x = letter as u8 - MIN_X as u8;
    let y = number - MIN_Y;

    LOCAL_POSITIONS.write().unwrap().insert(
        ctx.author().id,
        LocalPosition {
            x,
            y,
            canteen,
            expires: Instant::now() + duration,
        },
    );

    if has_api_token(ctx)
        && let Err(e) =
            api_add_position(ctx, x, y, canteen, duration, public.unwrap_or(false)).await
    {
        warn!("Failed to add position to mensaplan API: {e:?}");
    }

    show_plan(ctx, Some(canteen)).await
}

async fn api_add_position(
    ctx: Context<'_>,
    x: u8,
    y: u8,
    canteen: Canteen,
    duration: Duration,
    public: bool,
) -> anyhow::Result<()> {
    let user_id = match API_USER_CACHE.get(&ctx.author().id) {
        Some(id) => id,
        None => {
            let auth = auth_id(ctx.author().id);
            let body = json!({"user": {
                "id": 0,
                "auth_id": auth,
                "name": ctx.author().name,
                "avatar": get_avatar_url(&ctx, ctx.author()).await?,
                "default_public": false,
            }});
            let id = api_post(ctx, &format!("/users/auth/{auth}"), &body)
                .await?
                .json::<ApiId>()
                .await?
                .id;
            API_USER_CACHE.insert(ctx.author().id, id);
            id
        }
    };

    if let Some(guild_id) = ctx.guild_id() {
        let group_id = match API_GROUP_CACHE.get(&guild_id) {
            Some(id) => id,
            None => {
                let body = json!({"group": {
                    "id": 0,
                    "name": guild_id.name(ctx).unwrap_or_else(|| format!("Server {guild_id}")),
                    "avatar": guild_id
                        .to_partial_guild(ctx)
                        .await?
                        .icon_url()
                        .unwrap_or_default(),
                    "server_id": guild_id.get(),
                }});
                let id = api_post(ctx, "/groups", &body)
                    .await?
                    .json::<ApiId>()
                    .await?
                    .id;
                API_GROUP_CACHE.insert(guild_id, id);
                id
            }
        };
        api_post(
            ctx,
            "/groups/join",
            &json!({ "group_id": group_id, "user_id": user_id }),
        )
        .await?;
    }

    let (x, y) = grid_to_percent(x, y);
    api_post(
        ctx,
        "/positions",
        &json!({"position": {
            "x": x,
            "y": y,
            "owner_id": user_id,
            "canteen": canteen.api_id(),
            "public": public,
            "expires_in": (duration.as_secs() / 60).max(1),
        }}),
    )
    .await?;

    Ok(())
}

#[poise::command(slash_command, prefix_command)]
pub(crate) async fn delete(ctx: Context<'_>) -> anyhow::Result<()> {
    ctx.defer().await?;

    LOCAL_POSITIONS.write().unwrap().remove(&ctx.author().id);

    if has_api_token(ctx)
        && let Err(e) = api_send(
            ctx,
            Method::DELETE,
            &format!("/positions/user/{}", auth_id(ctx.author().id)),
        )
        .await
    {
        warn!("Failed to delete position from mensaplan API: {e:?}");
    }

    ctx.reply("Position deleted").await?;
    Ok(())
}

/// see the plan
#[poise::command(slash_command, prefix_command)]
pub(crate) async fn show(
    ctx: Context<'_>,
    #[description = "Canteen / floor to show; defaults to active floors (or OG if empty)"]
    canteen: Option<Canteen>,
) -> anyhow::Result<()> {
    ctx.defer().await?;
    show_plan(ctx, canteen).await
}

fn stitch_images(imgs: &[DynamicImage], size: u32) -> DynamicImage {
    match imgs {
        [] => DynamicImage::new_rgba8(size, size),
        [img] => img.resize_exact(size, size, FilterType::Triangle),
        _ => {
            let n = imgs.len() as u32;
            let cols = (n - 1).isqrt() + 1;
            let rows = n.div_ceil(cols);
            let (cell_w, cell_h) = (size / cols, size / rows);

            let mut canvas = DynamicImage::new_rgba8(size, size);
            for (i, img) in imgs.iter().enumerate() {
                let (col, row) = (i as u32 % cols, i as u32 / cols);
                let resized = img.resize_exact(cell_w, cell_h, FilterType::Triangle);
                image::imageops::overlay(
                    &mut canvas,
                    &resized,
                    (col * cell_w) as i64,
                    (row * cell_h) as i64,
                );
            }
            canvas
        }
    }
}

async fn api_get_grouped_avatars(
    ctx: Context<'_>,
    guild_id: GuildId,
    canteen_filter: Option<Canteen>,
) -> anyhow::Result<GroupedAvatars> {
    let positions = api_send(
        ctx,
        Method::GET,
        &format!("/positions/server/{}", guild_id.get()),
    )
    .await?
    .json::<Vec<MPPosition>>()
    .await?;

    let filtered: Vec<_> = positions
        .into_iter()
        .filter_map(|pos| match pos.canteen() {
            Some(c) if canteen_filter.is_none_or(|f| f == c) => {
                Some(((c, percent_to_grid(pos.x, pos.y)), pos.avatar))
            }
            Some(_) => None,
            None => {
                warn!(
                    "Ignoring position {} with unknown canteen {:?}",
                    pos.id, pos.canteen
                );
                None
            }
        })
        .collect();

    let avatars = try_join_all(filtered.iter().map(|(_, url)| load_avatar(url.clone()))).await?;
    Ok(filtered
        .into_iter()
        .map(|(key, _)| key)
        .zip(avatars)
        .into_group_map())
}

async fn local_get_grouped_avatars(
    ctx: Context<'_>,
    canteen_filter: Option<Canteen>,
) -> anyhow::Result<GroupedAvatars> {
    let now = Instant::now();
    let entries: Vec<_> = {
        let mut positions = LOCAL_POSITIONS.write().unwrap();
        positions.retain(|_, pos| now < pos.expires);
        positions
            .iter()
            .filter(|(_, pos)| canteen_filter.is_none_or(|f| f == pos.canteen))
            .map(|(&id, pos)| (id, (pos.canteen, (pos.x, pos.y))))
            .collect()
    };

    let avatars = try_join_all(entries.iter().map(|&(id, _)| async move {
        let user = id.to_user(ctx).await?;
        load_avatar(get_avatar_url(&ctx, &user).await?).await
    }))
    .await?;

    Ok(entries
        .into_iter()
        .map(|(_, key)| key)
        .zip(avatars)
        .into_group_map())
}

fn select_canteens_to_show(requested: Option<Canteen>, grouped: &GroupedAvatars) -> Vec<Canteen> {
    if let Some(c) = requested {
        return vec![c];
    }
    let active: Vec<_> = Canteen::ALL
        .into_iter()
        .filter(|&c| grouped.keys().any(|&(gc, _)| gc == c))
        .collect();
    if active.is_empty() {
        vec![Canteen::default()]
    } else {
        active
    }
}

fn render_plan(
    base: &DynamicImage,
    canteen: Canteen,
    grouped: &GroupedAvatars,
) -> anyhow::Result<Vec<u8>> {
    let mut image = base.clone();

    for (&(c, (tx, ty)), imgs) in grouped {
        if c == canteen {
            let stitch = stitch_images(imgs, SCALING);
            image.copy_from(
                &stitch,
                X_OFFSET + tx as u32 * SCALING,
                Y_OFFSET + ty as u32 * SCALING,
            )?;
        }
    }

    let mut output_bytes = Vec::new();
    image.write_with_encoder(PngEncoder::new(&mut output_bytes))?;
    Ok(output_bytes)
}

async fn show_plan(ctx: Context<'_>, canteen: Option<Canteen>) -> anyhow::Result<()> {
    let api_avatars = if has_api_token(ctx)
        && let Some(guild_id) = ctx.guild_id()
    {
        api_get_grouped_avatars(ctx, guild_id, canteen)
            .await
            .inspect_err(|e| {
                warn!("Failed to fetch positions from mensaplan API, falling back to local state: {e:?}");
            })
            .ok()
    } else {
        None
    };

    let grouped_avatars = match api_avatars {
        Some(avatars) => avatars,
        None => local_get_grouped_avatars(ctx, canteen).await?,
    };

    let canteens_to_show = select_canteens_to_show(canteen, &grouped_avatars);

    let mut reply = CreateReply::default().content(
        canteens_to_show
            .iter()
            .map(ChoiceParameter::name)
            .join(" / "),
    );
    for c in canteens_to_show {
        let bytes = render_plan(c.base_image(), c, &grouped_avatars)?;
        reply = reply.attachment(CreateAttachment::bytes(bytes, c.filename()));
    }

    debug!("Sending updated mensa plan");
    ctx.send(reply).await?;
    Ok(())
}

fn parse_position(input: &str) -> anyhow::Result<(char, u8)> {
    let (letter, digits) = match input.trim().as_bytes() {
        [first, rest @ ..] if first.is_ascii_alphabetic() => (*first, rest),
        [rest @ .., last] if last.is_ascii_alphabetic() => (*last, rest),
        _ => {
            return Err(UserError::err(
                "Invalid position format (e.g., \"A1\", \"B10\")",
            ));
        }
    };

    let letter = letter.to_ascii_uppercase() as char;
    let number: u8 = std::str::from_utf8(digits)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| UserError::err("Invalid number in position"))?;

    if (MIN_X..=MAX_X).contains(&letter) && (MIN_Y..=MAX_Y).contains(&number) {
        Ok((letter, number))
    } else {
        Err(UserError::err(format!(
            "Position out of bounds. Letters must be {MIN_X}-{MAX_X}, numbers must be {MIN_Y}-{MAX_Y}"
        )))
    }
}

fn grid_to_percent(xg: u8, yg: u8) -> (f32, f32) {
    (
        (xg as f32 + 0.5) * 100. / X_SCALE,
        (yg as f32 + 0.5) * 100. / Y_SCALE,
    )
}

fn percent_to_grid(xp: f32, yp: f32) -> (u8, u8) {
    (
        (xp * X_SCALE / 100.).floor().clamp(0., X_SCALE - 1.) as u8,
        (yp * Y_SCALE / 100.).floor().clamp(0., Y_SCALE - 1.) as u8,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use image::DynamicImage;
    use poise::serenity_prelude::json;

    use super::{
        Canteen, GroupedAvatars, MPPosition, SCALING, X_OFFSET, X_SCALE, Y_OFFSET, Y_SCALE,
        grid_to_percent, parse_position, percent_to_grid, render_plan, select_canteens_to_show,
    };

    #[test]
    fn test_canteen_api_id_roundtrip() {
        for canteen in Canteen::ALL {
            assert_eq!(Canteen::from_api_id(canteen.api_id()), Some(canteen));
            assert_eq!(canteen.filename(), format!("{}.png", canteen.api_id()));
        }
        assert_eq!(Canteen::from_api_id("unknown-canteen"), None);
    }

    #[test]
    fn test_position_deserialization() {
        let with_canteen: MPPosition = json::from_value(json::json!({
            "id": 1,
            "name": "alice",
            "avatar": "https://example.com/a.png",
            "x": 25.0,
            "y": 50.0,
            "canteen": "stucafe-garching"
        }))
        .unwrap();
        assert_eq!(with_canteen.canteen(), Some(Canteen::StuBistroGarching));

        let without_canteen: MPPosition = json::from_value(json::json!({
            "id": 2,
            "name": "bob",
            "avatar": "https://example.com/b.png",
            "x": 10.0,
            "y": 20.0
        }))
        .unwrap();
        assert_eq!(without_canteen.canteen(), Some(Canteen::MensaGarching));
    }

    #[test]
    fn test_select_canteens_to_show() {
        let empty: GroupedAvatars = HashMap::new();
        assert_eq!(
            select_canteens_to_show(None, &empty),
            vec![Canteen::MensaGarching]
        );
        assert_eq!(
            select_canteens_to_show(Some(Canteen::StuBistroGarching), &empty),
            vec![Canteen::StuBistroGarching]
        );

        let mut eg_only: GroupedAvatars = HashMap::new();
        eg_only.insert(
            (Canteen::StuBistroGarching, (0, 0)),
            vec![DynamicImage::new_rgba8(10, 10)],
        );
        assert_eq!(
            select_canteens_to_show(None, &eg_only),
            vec![Canteen::StuBistroGarching]
        );
        assert_eq!(
            select_canteens_to_show(Some(Canteen::MensaGarching), &eg_only),
            vec![Canteen::MensaGarching]
        );

        let mut both = eg_only;
        both.insert(
            (Canteen::MensaGarching, (1, 1)),
            vec![DynamicImage::new_rgba8(10, 10)],
        );
        assert_eq!(
            select_canteens_to_show(None, &both),
            vec![Canteen::MensaGarching, Canteen::StuBistroGarching]
        );
    }

    #[test]
    fn test_render_plans() {
        let base = DynamicImage::new_rgba8(
            X_OFFSET + X_SCALE as u32 * SCALING,
            Y_OFFSET + Y_SCALE as u32 * SCALING,
        );
        let mut grouped = GroupedAvatars::new();
        for canteen in Canteen::ALL {
            grouped.insert((canteen, (0, 0)), vec![DynamicImage::new_rgba8(16, 16)]);
            grouped.insert((canteen, (9, 9)), vec![DynamicImage::new_rgba8(16, 16)]);
            let png = render_plan(&base, canteen, &grouped).unwrap();
            assert!(!png.is_empty());
        }
    }

    #[test]
    fn test_grid_percent_conversion() {
        let cases = [
            ((0, 0), (5.0, 5.0)),
            ((9, 9), (95.0, 95.0)),
            ((0, 9), (5.0, 95.0)),
            ((9, 0), (95.0, 5.0)),
            ((4, 7), (45.0, 75.0)),
        ];

        for ((gx, gy), (px, py)) in cases {
            assert_eq!(grid_to_percent(gx, gy), (px, py));
            assert_eq!(percent_to_grid(px, py), (gx, gy));
        }

        // Every cell in the 10x10 grid should round-trip cleanly
        for gx in 0..10 {
            for gy in 0..10 {
                let (px, py) = grid_to_percent(gx, gy);
                assert_eq!(percent_to_grid(px, py), (gx, gy));
            }
        }
    }

    #[test]
    fn test_percent_to_grid_boundaries() {
        assert_eq!(percent_to_grid(0.0, 0.0), (0, 0));
        assert_eq!(percent_to_grid(9.99, 9.99), (0, 0));
        assert_eq!(percent_to_grid(10.0, 10.0), (1, 1));
        assert_eq!(percent_to_grid(89.99, 90.0), (8, 9));
        assert_eq!(percent_to_grid(99.99, 99.99), (9, 9));
        assert_eq!(percent_to_grid(100.0, 100.0), (9, 9));
        // Out-of-range values clamp safely within the grid
        assert_eq!(percent_to_grid(-5.0, 105.0), (0, 9));
    }

    #[test]
    fn test_parse_position() {
        for x in 'A'..='J' {
            for y in 1..=10 {
                assert_eq!(parse_position(&format!("{x}{y}")).unwrap(), (x, y));
                assert_eq!(parse_position(&format!("{y}{x}")).unwrap(), (x, y));
            }
        }
    }

    #[test]
    fn test_reject_invalid_position() {
        for invalid in ["A11", "K5", "A", "10", "", "ä1", "A1A"] {
            assert!(
                parse_position(invalid).is_err(),
                "expected err for {invalid:?}"
            );
        }
    }
}
