// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! The HTTP API. `docs/openapi.json` describes it, made from this.

use std::{
    convert::Infallible,
    io::ErrorKind,
    net::IpAddr,
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, FromRequest, FromRequestParts, Path, Query, Request, State,
        rejection::JsonRejection,
    },
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response, Sse, sse},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::AsyncWriteExt;
use tokio_stream::{Stream, StreamExt, wrappers::WatchStream};
use tower_http::{
    compression::CompressionLayer, services::ServeFile, timeout::RequestBodyTimeoutLayer,
};
use tracing::{error, warn};
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::{
    router::{OpenApiRouter, UtoipaMethodRouterExt},
    routes,
};
use uuid::Uuid;

use crate::{
    app::App,
    browse::{self, Filter, Statuses},
    db::{Answer, CoverAt, Refusal},
    lookup::LARGEST_COVER,
    model::*,
    pairing::{self, Poll},
    server::Peer,
    uploads::Uploads,
};

/// Who is asking.
#[derive(Clone)]
pub struct User {
    pub name: String,
    pub admin: bool,
    pub device: String,
}

pub struct Error(StatusCode, String);

impl Error {
    fn new(status: StatusCode, problem: impl Into<String>) -> Error {
        Error(status, problem.into())
    }

    fn not_found() -> Error {
        Self::new(StatusCode::NOT_FOUND, "there's no such thing")
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(ErrorBody { error: self.1 })).into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(e: E) -> Error {
        error!("{:#}", e.into());
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "something went wrong; the log says what",
        )
    }
}

type Result<T, E = Error> = std::result::Result<T, E>;

/// Turns a refusal into the answer that says so.
fn answer<T>(answer: Answer<T>) -> Result<T> {
    answer?.map_err(|refusal| match refusal {
        Refusal::NotFound => Error::not_found(),
        Refusal::Forbidden => Error::new(StatusCode::FORBIDDEN, "that's someone else's"),
        Refusal::Conflict(problem) => Error::new(StatusCode::CONFLICT, problem),
        Refusal::Gone => Error::new(StatusCode::GONE, "it was deleted since"),
        Refusal::Invalid(problem) => Error::new(StatusCode::UNPROCESSABLE_ENTITY, problem),
    })
}

/// `Json` whose errors look like the others.
pub struct Body<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Body<T> {
    type Rejection = Error;

    async fn from_request(request: Request, state: &S) -> Result<Self> {
        match Json::from_request(request, state).await {
            Ok(Json(body)) => Ok(Body(body)),
            Err(e @ JsonRejection::JsonDataError(_)) => {
                Err(Error::new(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()))
            }
            Err(e) => Err(Error::new(e.status(), e.body_text())),
        }
    }
}

/// `Query` whose errors look like the others.
struct Params<T>(T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequestParts<S> for Params<T> {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self> {
        match Query::from_request_parts(parts, state).await {
            Ok(Query(query)) => Ok(Params(query)),
            Err(e) => Err(Error::new(e.status(), e.body_text())),
        }
    }
}

type Shared = State<Arc<App>>;

/// The cookie media players can send the token in.
const COOKIE: &str = "play_by_play_token";

fn token(headers: &HeaderMap, method: &Method) -> Option<String> {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok()?.strip_prefix("Bearer "));
    if let Some(token) = bearer {
        return Some(token.trim().to_owned());
    }
    // Players that can't set a header can often set a cookie. Only for reading,
    // so that no other site can have a browser change anything.
    if method != Method::GET && method != Method::HEAD {
        return None;
    }
    let cookies = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|h| h.to_str().ok());
    let mut pairs = cookies
        .flat_map(|c| c.split(';'))
        .filter_map(|c| c.trim().split_once('='));
    pairs
        .find(|(name, _)| *name == COOKIE)
        .map(|(_, token)| token.to_owned())
}

async fn authenticate(State(app): Shared, mut request: Request, next: Next) -> Response {
    let refused = || {
        let mut response =
            Error::new(StatusCode::UNAUTHORIZED, "this needs a device's token").into_response();
        let bearer = HeaderValue::from_static("Bearer");
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, bearer);
        response
    };
    let Some(token) = token(request.headers(), request.method()) else {
        return refused();
    };
    let device = app.db().device(&pairing::hash(&token), Timestamp::now());
    let (name, device) = match device {
        Ok(Some(found)) => found,
        Ok(None) => return refused(),
        Err(e) => return Error::from(e).into_response(),
    };
    // Someone taken out of the configuration can't get in any more.
    let Some(config) = app.users.get(&name) else {
        return refused();
    };
    request.extensions_mut().insert(User {
        name,
        admin: config.admin,
        device,
    });
    next.run(request).await
}

/// Who's asking. Only what the nearest proxy added says so: the rest can be made up.
fn client(behind_proxy: bool, peer: Option<IpAddr>, headers: &HeaderMap) -> Option<IpAddr> {
    let forwarded = || {
        let last = headers.get_all("x-forwarded-for").iter().next_back()?;
        last.to_str().ok()?.rsplit(',').next()?.trim().parse().ok()
    };
    if behind_proxy {
        forwarded().or(peer)
    } else {
        peer
    }
}

/// For answers that don't say otherwise: nothing here is a page, and a book could
/// have scripts in it.
async fn harden(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; sandbox; frame-ancestors 'none'",
        ),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

fn admin(user: &User) -> Result<()> {
    if user.admin {
        Ok(())
    } else {
        Err(Error::new(StatusCode::FORBIDDEN, "only admins can do that"))
    }
}

fn now() -> i64 {
    Timestamp::now().as_second()
}

/// Whether the server and its database answer.
#[utoipa::path(get, path = "/health", tag = "server", responses((status = 200)))]
async fn health(State(app): Shared) -> Result<&'static str> {
    app.db().ping()?;
    Ok("ok")
}

/// Ask for access for a new device. Show the code, and poll until it's approved.
#[utoipa::path(post, path = "/pair", tag = "devices", request_body = PairRequest, responses(
    (status = 200, body = PairStart),
    (status = 403, body = ErrorBody, description = "Pairing is turned off"),
    (status = 429, body = ErrorBody, description = "Too many devices are waiting"),
))]
async fn pair(
    State(app): Shared,
    peer: Option<Extension<Peer>>,
    headers: HeaderMap,
    Body(body): Body<PairRequest>,
) -> Result<Json<PairStart>> {
    let from = client(app.behind_proxy, peer.map(|p| p.0.0), &headers);
    if !app.pairing {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "pairing is turned off on this server",
        ));
    }
    let name = pairing::device_name(&body.name).ok_or_else(|| {
        Error::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a device needs a name of 1 to 40 characters",
        )
    })?;
    let start = app.pairings.start(name, from, now());
    start.map(Json).ok_or_else(|| {
        Error::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many devices are waiting; try again later",
        )
    })
}

/// Collect the token once the code is approved. It's given out once.
#[utoipa::path(get, path = "/pair/{poll_id}", tag = "devices", params(("poll_id" = String, Path)), responses(
    (status = 200, body = NewDevice),
    (status = 202, description = "Not approved yet"),
    (status = 404, body = ErrorBody, description = "Expired, refused or collected"),
))]
async fn poll(State(app): Shared, Path(poll_id): Path<String>) -> Response {
    match app.pairings.poll(&poll_id, now()) {
        Poll::Waiting => StatusCode::ACCEPTED.into_response(),
        Poll::Approved(device) => Json(device).into_response(),
        Poll::Gone => Error::not_found().into_response(),
    }
}

/// Who the token belongs to.
#[utoipa::path(get, path = "/me", tag = "devices", responses((status = 200, body = Me)))]
async fn me(State(app): Shared, Extension(user): Extension<User>) -> Json<Me> {
    Json(Me {
        uploads: user.admin && app.uploads.is_some(),
        user: user.name,
        admin: user.admin,
        device: user.device,
    })
}

/// Devices waiting for approval. Admins only.
#[utoipa::path(get, path = "/pairings", tag = "devices", responses((status = 200, body = [Pairing])))]
async fn pairings(
    State(app): Shared,
    Extension(user): Extension<User>,
) -> Result<Json<Vec<Pairing>>> {
    admin(&user)?;
    Ok(Json(app.pairings.waiting(now())))
}

/// The user a device is for: the one named, or the only one.
fn device_user(app: &App, name: Option<&str>) -> Result<String> {
    let invalid = |problem: String| Error::new(StatusCode::UNPROCESSABLE_ENTITY, problem);
    match name {
        Some(name) if app.users.contains_key(name) => Ok(name.to_owned()),
        Some(name) => Err(invalid(format!("there's no user {name}"))),
        None if app.users.len() == 1 => Ok(app.users.keys().next().cloned().unwrap_or_default()),
        None => Err(invalid("say which user it's for".to_owned())),
    }
}

/// Approve a device's code. Admins only.
#[utoipa::path(post, path = "/pairings/{code}", tag = "devices", params(("code" = String, Path)),
    request_body = Approval, responses((status = 204), (status = 404, body = ErrorBody)))]
async fn approve(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(code): Path<String>,
    Body(body): Body<Approval>,
) -> Result<StatusCode> {
    admin(&user)?;
    let owner = device_user(&app, body.user.as_deref())?;
    let add = |name: &str, token: &str| {
        app.db()
            .add_device(&owner, name, &pairing::hash(token), Timestamp::now())
    };
    match app.pairings.approve(&code, &owner, now(), add)? {
        Some(_) => Ok(StatusCode::NO_CONTENT),
        None => Err(Error::not_found()),
    }
}

/// Refuse a device's code. Admins only.
#[utoipa::path(delete, path = "/pairings/{code}", tag = "devices", params(("code" = String, Path)),
    responses((status = 204), (status = 404, body = ErrorBody)))]
async fn refuse(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(code): Path<String>,
) -> Result<StatusCode> {
    admin(&user)?;
    if app.pairings.refuse(&code, now()) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Error::not_found())
    }
}

/// Every device for an admin, and one's own for others.
#[utoipa::path(get, path = "/devices", tag = "devices", responses((status = 200, body = [Device])))]
async fn devices(
    State(app): Shared,
    Extension(user): Extension<User>,
) -> Result<Json<Vec<Device>>> {
    let mut devices = app.db().devices()?;
    devices.retain(|d| user.admin || d.user == user.name);
    Ok(Json(devices))
}

/// Revoke a device's token.
#[utoipa::path(delete, path = "/devices/{id}", tag = "devices", params(("id" = i64, Path)),
    responses((status = 204), (status = 404, body = ErrorBody)))]
async fn remove_device(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<i64>,
) -> Result<StatusCode> {
    let db = app.db();
    let allowed = db
        .devices()?
        .iter()
        .any(|d| d.id == id && (user.admin || d.user == user.name));
    if allowed && db.remove_device(id)? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Error::not_found())
    }
}

/// What's in the library, and how the last scan went. Admins only.
#[utoipa::path(get, path = "/status", tag = "server", responses((status = 200, body = Status)))]
async fn status(State(app): Shared, Extension(user): Extension<User>) -> Result<Json<Status>> {
    admin(&user)?;
    let books = app.db().books()?;
    let count = |has: fn(&BookSummary) -> bool| books.iter().filter(|b| has(b)).count();
    let scans = app.scans().clone();
    Ok(Json(Status {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        books: books.len(),
        audiobooks: count(|b| b.duration.is_some()),
        ebooks: count(|b| b.text_type.is_some()),
        both: count(|b| b.duration.is_some() && b.text_type.is_some()),
        users: app.users.keys().cloned().collect(),
        admins: app
            .users
            .iter()
            .filter(|(_, u)| u.admin)
            .map(|(name, _)| name.clone())
            .collect(),
        scanning: scans.scanning,
        scanned: scans.ended,
        problems: scans.problems,
    }))
}

/// Look for new books now. Admins only.
#[utoipa::path(post, path = "/scan", tag = "server", responses((status = 202)))]
async fn scan(State(app): Shared, Extension(user): Extension<User>) -> Result<StatusCode> {
    admin(&user)?;
    app.request_scan();
    Ok(StatusCode::ACCEPTED)
}

/// Your books, filtered and sorted.
#[utoipa::path(get, path = "/books", tag = "books", params(Filter),
    responses((status = 200, body = [BookSummary]), (status = 400, body = ErrorBody)))]
async fn books(
    State(app): Shared,
    Extension(user): Extension<User>,
    Params(filter): Params<Filter>,
) -> Result<Json<Vec<BookSummary>>> {
    let (books, statuses) = library(&app, &user)?;
    Ok(Json(browse::filter(books, &filter, &statuses)))
}

/// Every book by title, and how far someone is in them.
fn library(app: &App, user: &User) -> Result<(Vec<BookSummary>, Statuses)> {
    let db = app.db();
    Ok((db.books()?, db.statuses(&user.name)?))
}

/// Every series, with its books in reading order and how far you are. A book in
/// several series is in each.
#[utoipa::path(get, path = "/series", tag = "books", responses((status = 200, body = [SeriesGroup])))]
async fn series(
    State(app): Shared,
    Extension(user): Extension<User>,
) -> Result<Json<Vec<SeriesGroup>>> {
    let (books, statuses) = library(&app, &user)?;
    Ok(Json(browse::series(&books, &statuses)))
}

/// Every author by last name, with their books. Spellings of a name that differ in
/// case, punctuation or order are one person.
#[utoipa::path(get, path = "/authors", tag = "books", responses((status = 200, body = [Person])))]
async fn authors(State(app): Shared) -> Result<Json<Vec<Person>>> {
    let books = app.db().books()?;
    Ok(Json(browse::people(&books, |b| &b.authors)))
}

/// Every narrator, like the authors.
#[utoipa::path(get, path = "/narrators", tag = "books", responses((status = 200, body = [Person])))]
async fn narrators(State(app): Shared) -> Result<Json<Vec<Person>>> {
    let books = app.db().books()?;
    Ok(Json(browse::people(&books, |b| &b.narrators)))
}

/// Every genre, and how many books are in it.
#[utoipa::path(get, path = "/genres", tag = "books", responses((status = 200, body = [Genre])))]
async fn genres(State(app): Shared) -> Result<Json<Vec<Genre>>> {
    let books = app.db().books()?;
    Ok(Json(browse::genres(&books)))
}

/// A book, with its files, chapters, contents and your progress.
#[utoipa::path(get, path = "/books/{id}", tag = "books", params(("id" = String, Path)),
    responses((status = 200, body = Book), (status = 404, body = ErrorBody)))]
async fn book(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<Json<Book>> {
    app.db()
        .book(&id, &user.name)?
        .map(Json)
        .ok_or_else(Error::not_found)
}

fn changed(app: &App, user: &User, id: &str) -> Result<Json<Book>> {
    app.announce();
    app.db()
        .book(id, &user.name)?
        .map(Json)
        .ok_or_else(Error::not_found)
}

/// Change details. They then no longer follow the files; null undoes that.
/// Admins only.
#[utoipa::path(patch, path = "/books/{id}", tag = "editing", params(("id" = String, Path)),
    request_body = DetailsChange, responses((status = 200, body = Book), (status = 422, body = ErrorBody)))]
async fn edit(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(changes): Body<serde_json::Map<String, serde_json::Value>>,
) -> Result<Json<Book>> {
    admin(&user)?;
    answer(app.db().edit(&id, changes))?;
    changed(&app, &user, &id)
}

/// Replace the audio's chapters. Admins only.
#[utoipa::path(put, path = "/books/{id}/chapters", tag = "editing", params(("id" = String, Path)),
    request_body = [Chapter], responses((status = 200, body = Book), (status = 422, body = ErrorBody)))]
async fn set_chapters(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(chapters): Body<Vec<Chapter>>,
) -> Result<Json<Book>> {
    admin(&user)?;
    answer(app.db().set_chapters(&id, Some(&chapters)))?;
    changed(&app, &user, &id)
}

/// Go back to the files' own chapters. Admins only.
#[utoipa::path(delete, path = "/books/{id}/chapters", tag = "editing", params(("id" = String, Path)),
    responses((status = 200, body = Book)))]
async fn reset_chapters(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<Json<Book>> {
    admin(&user)?;
    answer(app.db().set_chapters(&id, None))?;
    changed(&app, &user, &id)
}

#[derive(Deserialize, IntoParams)]
struct CoverQuery {
    /// Resizes it to 200, 400 or 800 pixels wide, whichever is next larger.
    /// The original when left out.
    width: Option<u32>,
}

/// The cover, as JPEG when it's resized. Its `cover` value changes with it, so
/// add that to the address (`?v=`) to cache it for good.
#[utoipa::path(get, path = "/books/{id}/cover", tag = "books", params(("id" = String, Path), CoverQuery),
    responses((status = 200, content_type = "image/*", body = [u8]), (status = 404, body = ErrorBody)))]
async fn cover(
    State(app): Shared,
    Path(id): Path<String>,
    Params(query): Params<CoverQuery>,
) -> Result<Response> {
    let (at, version) = app.db().cover(&id)?.ok_or_else(Error::not_found)?;
    let _few = app.resizing.acquire().await?;
    let worker = app.clone();
    let read = move || match &at {
        CoverAt::File(path) if !worker.has(path) => Err(anyhow::anyhow!("it's gone")),
        _ => worker.covers.read(&at, &version, query.width),
    };
    let image = tokio::task::spawn_blocking(read).await?.map_err(|e| {
        // Could have the library's paths in it.
        warn!("the cover of {id}: {e:#}");
        Error::new(StatusCode::NOT_FOUND, "its cover can't be read")
    })?;
    let headers = [
        (header::CONTENT_TYPE, image.mime),
        (header::CACHE_CONTROL, "private, max-age=31536000"),
    ];
    Ok((headers, image.bytes).into_response())
}

async fn keep_cover(app: &Arc<App>, id: &str, bytes: Vec<u8>) -> Result<()> {
    let _few = app.resizing.acquire().await?;
    let keeper = app.clone();
    let name = tokio::task::spawn_blocking(move || keeper.covers.keep(&bytes)).await?;
    let name = name.map_err(|e| Error::new(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")))?;
    answer(app.db().set_cover(id, Some(&name)))?;
    Ok(())
}

/// Set a cover: a JPEG, PNG or WebP of up to 20 MB. Admins only.
#[utoipa::path(put, path = "/books/{id}/cover", tag = "editing", params(("id" = String, Path)),
    request_body(content = [u8], content_type = "image/*"),
    responses((status = 200, body = Book), (status = 422, body = ErrorBody)))]
async fn set_cover(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Json<Book>> {
    admin(&user)?;
    keep_cover(&app, &id, bytes.into()).await?;
    changed(&app, &user, &id)
}

/// Go back to the files' own cover. Admins only.
#[utoipa::path(delete, path = "/books/{id}/cover", tag = "editing", params(("id" = String, Path)),
    responses((status = 200, body = Book)))]
async fn reset_cover(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<Json<Book>> {
    admin(&user)?;
    answer(app.db().set_cover(&id, None))?;
    changed(&app, &user, &id)
}

async fn send(
    app: &Arc<App>,
    id: &str,
    format: Format,
    index: usize,
    request: Request,
) -> Result<Response> {
    let (path, mime) = app
        .db()
        .file(id, format, index)?
        .ok_or_else(Error::not_found)?;
    let (worker, file) = (app.clone(), path.clone());
    if !tokio::task::spawn_blocking(move || worker.has(&file)).await? {
        return Err(Error::not_found());
    }
    // Answers ranges, and If-Modified-Since.
    let mut response = ServeFile::new(path)
        .try_call(request)
        .await?
        .into_response();
    if response.status().is_success() {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, mime.parse()?);
        // Kept by players that want to, after asking whether it's still the same.
        let keep = HeaderValue::from_static("private, no-cache");
        response.headers_mut().insert(header::CACHE_CONTROL, keep);
    } else if response.status() == StatusCode::NOT_FOUND {
        // Gone since the last scan.
        return Err(Error::not_found());
    }
    Ok(response)
}

/// One of the audio files, by its index. Ranges work, so it can be streamed.
#[utoipa::path(get, path = "/books/{id}/audio/{index}", tag = "books",
    params(("id" = String, Path), ("index" = usize, Path)),
    responses((status = 200, content_type = "audio/*", body = [u8]), (status = 206), (status = 404, body = ErrorBody)))]
async fn audio(
    State(app): Shared,
    Path((id, index)): Path<(String, usize)>,
    request: Request,
) -> Result<Response> {
    send(&app, &id, Format::Audio, index, request).await
}

/// The ebook.
#[utoipa::path(get, path = "/books/{id}/text", tag = "books", params(("id" = String, Path)),
    responses((status = 200, content_type = "application/*", body = [u8]), (status = 206), (status = 404, body = ErrorBody)))]
async fn text(State(app): Shared, Path(id): Path<String>, request: Request) -> Result<Response> {
    send(&app, &id, Format::Text, 0, request).await
}

/// Put an ebook in with its audiobook, or the other way around, when a scan
/// didn't see they're the same. Everyone keeps their newest place. Admins only.
#[utoipa::path(post, path = "/books/{id}/merge", tag = "editing", params(("id" = String, Path)),
    request_body = MergeRequest, responses((status = 200, body = Book), (status = 422, body = ErrorBody)))]
async fn merge(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(body): Body<MergeRequest>,
) -> Result<Json<Book>> {
    admin(&user)?;
    answer(app.db().merge(&id, &body.other))?;
    changed(&app, &user, &id)
}

/// Make the ebook a book of its own, and return it. Admins only.
#[utoipa::path(post, path = "/books/{id}/split", tag = "editing", params(("id" = String, Path)),
    responses((status = 200, body = Book), (status = 422, body = ErrorBody)))]
async fn split(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<Json<Book>> {
    admin(&user)?;
    let new = answer(app.db().split(&id))?;
    changed(&app, &user, &new)
}

#[derive(Deserialize, IntoParams)]
struct MatchesQuery {
    /// Audible for an audiobook and Open Library for others, when left out.
    source: Option<Source>,
    /// Search for this title instead of the book's.
    title: Option<String>,
    author: Option<String>,
}

/// Look the book up. Nothing is changed. Admins only.
#[utoipa::path(get, path = "/books/{id}/matches", tag = "editing", params(("id" = String, Path), MatchesQuery),
    responses((status = 200, body = [Candidate]), (status = 502, body = ErrorBody)))]
async fn matches(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Params(query): Params<MatchesQuery>,
) -> Result<Json<Vec<Candidate>>> {
    admin(&user)?;
    let book = app.db().book(&id, "")?.ok_or_else(Error::not_found)?;
    let by_default = if book.audio.is_some() {
        Source::Audible
    } else {
        Source::OpenLibrary
    };
    let mut like = book.details;
    if query.title.is_some() || query.author.is_some() {
        like = Details {
            title: query.title.unwrap_or(like.title),
            authors: query.author.map_or(like.authors, |a| vec![a]),
            ..Details::default()
        };
    }
    let found = app
        .lookup
        .search(query.source.unwrap_or(by_default), &like)
        .await;
    found
        .map(Json)
        .map_err(|e| Error::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))
}

/// Seconds a recording may differ in length from the one chapters are for.
const SAME_RECORDING: f64 = 15.0;

/// Take the details of a match. Admins only.
#[utoipa::path(post, path = "/books/{id}/match", tag = "editing", params(("id" = String, Path)),
    request_body = MatchRequest, responses((status = 200, body = Book), (status = 422, body = ErrorBody),
    (status = 502, body = ErrorBody)))]
async fn take_match(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(body): Body<MatchRequest>,
) -> Result<Json<Book>> {
    admin(&user)?;
    let failed = |e: anyhow::Error| Error::new(StatusCode::BAD_GATEWAY, format!("{e:#}"));
    let book = app.db().book(&id, "")?.ok_or_else(Error::not_found)?;
    let found = app
        .lookup
        .find(body.source, &body.id, body.chapters)
        .await
        .map_err(failed)?;
    let found = found.ok_or_else(Error::not_found)?;
    // Everything is fetched and checked before anything is changed.
    let invalid = |problem: String| Error::new(StatusCode::UNPROCESSABLE_ENTITY, problem);
    let chapters = if body.chapters {
        let (length, chapters) = found
            .chapters
            .ok_or_else(|| invalid("it has no chapters".to_owned()))?;
        let ours = book.audio.map_or(0.0, |a| a.duration);
        if (length - ours).abs() > SAME_RECORDING {
            return Err(invalid(format!(
                "its chapters are for a recording of {length:.0} seconds, and this one has {ours:.0}"
            )));
        }
        Some(chapters)
    } else {
        None
    };
    let cover = match found.candidate.cover.filter(|_| body.cover) {
        Some(url) => Some(app.lookup.cover(&url).await.map_err(failed)?),
        None => None,
    };
    let edits = found.candidate.details.beyond(&Details::default());
    answer(app.db().edit(&id, edits))?;
    if let Some(chapters) = chapters {
        answer(app.db().set_chapters(&id, Some(&chapters)))?;
    }
    if let Some(cover) = cover {
        keep_cover(&app, &id, cover).await?;
    }
    changed(&app, &user, &id)
}

#[derive(Deserialize, IntoParams)]
struct PlaceQuery {
    /// Seconds into the audio. Give this, or a place in the text.
    audio: Option<f64>,
    href: Option<String>,
    progression: Option<f64>,
    total: Option<f64>,
}

/// A place in both formats, for one in either.
#[derive(Serialize, ToSchema)]
struct Converted {
    #[serde(flatten)]
    place: Place,
    matched_by: MatchedBy,
}

/// Find a place in the other format, without going there.
#[utoipa::path(get, path = "/books/{id}/place", tag = "progress", params(("id" = String, Path), PlaceQuery),
    responses((status = 200, body = Converted), (status = 422, body = ErrorBody)))]
async fn place(
    State(app): Shared,
    Path(id): Path<String>,
    Params(query): Params<PlaceQuery>,
) -> Result<Json<Converted>> {
    let text = (query.href.is_some() || query.total.is_some()).then_some(TextPlace {
        href: query.href,
        progression: query.progression,
        total: query.total,
        locator: None,
    });
    let (place, matched_by) = answer(app.db().convert(&id, query.audio, text.as_ref()))?;
    Ok(Json(Converted { place, matched_by }))
}

/// Say that two places are the same, when switching ends up in the wrong one.
/// Places around it are then matched by it too, for everyone.
#[utoipa::path(post, path = "/books/{id}/places", tag = "progress", params(("id" = String, Path)),
    request_body = Place, responses((status = 204), (status = 422, body = ErrorBody)))]
async fn add_place(
    State(app): Shared,
    Path(id): Path<String>,
    Body(place): Body<Place>,
) -> Result<StatusCode> {
    answer(app.db().add_place(&id, &place))?;
    app.announce();
    Ok(StatusCode::NO_CONTENT)
}

/// Forget all the places that were matched by hand. Admins only.
#[utoipa::path(delete, path = "/books/{id}/places", tag = "progress", params(("id" = String, Path)),
    responses((status = 204)))]
async fn clear_places(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<StatusCode> {
    admin(&user)?;
    app.db().clear_places(&id)?;
    app.announce();
    Ok(StatusCode::NO_CONTENT)
}

/// Where you are in every book you started, the latest first.
#[utoipa::path(get, path = "/progress", tag = "progress", responses((status = 200, body = [Progress])))]
async fn all_progress(
    State(app): Shared,
    Extension(user): Extension<User>,
) -> Result<Json<Vec<Progress>>> {
    Ok(Json(app.db().all_progress(&user.name)?))
}

/// Say where you are. The latest `at` wins, so devices that were offline can send
/// theirs whenever they're back.
#[utoipa::path(put, path = "/books/{id}/progress", tag = "progress", params(("id" = String, Path)),
    request_body = ProgressUpdate, responses((status = 200, body = ProgressResult), (status = 422, body = ErrorBody)))]
async fn set_progress(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(update): Body<ProgressUpdate>,
) -> Result<Json<ProgressResult>> {
    let result = app
        .db()
        .set_progress(&id, &user.name, &user.device, &update, Timestamp::now());
    let result = answer(result)?;
    app.announce();
    Ok(Json(result))
}

/// Forget your progress in a book, and the places you left.
#[utoipa::path(delete, path = "/books/{id}/progress", tag = "progress", params(("id" = String, Path)),
    responses((status = 204)))]
async fn clear_progress(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<StatusCode> {
    app.db().clear_progress(&id, &user.name, Timestamp::now())?;
    app.announce();
    Ok(StatusCode::NO_CONTENT)
}

/// The last 50 places you left by jumping, switching device or format, or coming
/// back later: to undo a wrong one.
#[utoipa::path(get, path = "/books/{id}/history", tag = "progress", params(("id" = String, Path)),
    responses((status = 200, body = [PastPlace])))]
async fn history(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<Json<Vec<PastPlace>>> {
    Ok(Json(app.db().history(&id, &user.name)?))
}

/// An id a client made up, written the one way.
fn own_id(id: &str) -> Result<String> {
    let id = Uuid::parse_str(id).map(|id| id.to_string());
    id.map_err(|_| Error::new(StatusCode::UNPROCESSABLE_ENTITY, "the id has to be a UUID"))
}

#[derive(Deserialize, IntoParams)]
struct AtQuery {
    /// When it was deleted on the device: something changed later stays. Now when
    /// left out.
    #[param(value_type = Option<String>, format = DateTime)]
    at: Option<Timestamp>,
}

impl AtQuery {
    fn at(&self) -> Timestamp {
        let now = Timestamp::now();
        self.at.unwrap_or(now).min(now)
    }
}

/// All your bookmarks and highlights, by book and place.
#[utoipa::path(get, path = "/annotations", tag = "annotations", responses((status = 200, body = [Annotation])))]
async fn all_annotations(
    State(app): Shared,
    Extension(user): Extension<User>,
) -> Result<Json<Vec<Annotation>>> {
    Ok(Json(app.db().annotations(&user.name, None)?))
}

/// Your bookmarks and highlights in a book, by place.
#[utoipa::path(get, path = "/books/{id}/annotations", tag = "annotations", params(("id" = String, Path)),
    responses((status = 200, body = [Annotation])))]
async fn annotations(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<Json<Vec<Annotation>>> {
    Ok(Json(app.db().annotations(&user.name, Some(&id))?))
}

/// Make or change a bookmark or highlight. The id is a UUID the client makes up, so
/// sending it again is safe. The latest `changed` wins.
#[utoipa::path(put, path = "/annotations/{id}", tag = "annotations", params(("id" = String, Path)),
    request_body = AnnotationUpdate, responses((status = 200, body = AnnotationResult),
    (status = 410, body = ErrorBody, description = "It was deleted since"), (status = 422, body = ErrorBody)))]
async fn set_annotation(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(update): Body<AnnotationUpdate>,
) -> Result<Json<AnnotationResult>> {
    let id = own_id(&id)?;
    let result = app
        .db()
        .set_annotation(&user.name, &id, &update, Timestamp::now());
    let result = answer(result)?;
    app.announce();
    Ok(Json(result))
}

/// Delete a bookmark or highlight.
#[utoipa::path(delete, path = "/annotations/{id}", tag = "annotations", params(("id" = String, Path), AtQuery),
    responses((status = 204)))]
async fn delete_annotation(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Params(query): Params<AtQuery>,
) -> Result<StatusCode> {
    app.db()
        .delete_annotation(&user.name, &own_id(&id)?, query.at())?;
    app.announce();
    Ok(StatusCode::NO_CONTENT)
}

/// Your collections and everyone's shared ones, by name.
#[utoipa::path(get, path = "/collections", tag = "collections", responses((status = 200, body = [Collection])))]
async fn collections(
    State(app): Shared,
    Extension(user): Extension<User>,
) -> Result<Json<Vec<Collection>>> {
    Ok(Json(app.db().collections(&user.name)?))
}

/// A collection with its books.
#[utoipa::path(get, path = "/collections/{id}", tag = "collections", params(("id" = String, Path)),
    responses((status = 200, body = CollectionBooks), (status = 404, body = ErrorBody)))]
async fn collection(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<Json<CollectionBooks>> {
    let found = app.db().collection(&user.name, &id)?;
    let (collection, books) = found.ok_or_else(Error::not_found)?;
    Ok(Json(CollectionBooks { collection, books }))
}

/// Make or replace a collection. The id is a UUID the client makes up. The latest
/// `changed` wins. Shared ones can be changed by who made them and by admins.
#[utoipa::path(put, path = "/collections/{id}", tag = "collections", params(("id" = String, Path)),
    request_body = CollectionUpdate, responses((status = 200, body = CollectionResult),
    (status = 403, body = ErrorBody), (status = 410, body = ErrorBody, description = "It was deleted since"),
    (status = 422, body = ErrorBody)))]
async fn set_collection(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(update): Body<CollectionUpdate>,
) -> Result<Json<CollectionResult>> {
    let id = own_id(&id)?;
    let result = app
        .db()
        .set_collection(&user.name, user.admin, &id, &update, Timestamp::now());
    let result = answer(result)?;
    app.announce();
    Ok(Json(result))
}

/// Delete a collection. Its books stay.
#[utoipa::path(delete, path = "/collections/{id}", tag = "collections", params(("id" = String, Path), AtQuery),
    responses((status = 204), (status = 403, body = ErrorBody)))]
async fn delete_collection(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Params(query): Params<AtQuery>,
) -> Result<StatusCode> {
    let id = own_id(&id)?;
    answer(
        app.db()
            .delete_collection(&user.name, user.admin, &id, query.at()),
    )?;
    app.announce();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, IntoParams)]
struct SessionsQuery {
    book: Option<String>,
    /// Those that started before this. The last one's `started` gets the next page.
    #[param(value_type = Option<String>, format = DateTime)]
    before: Option<Timestamp>,
}

/// When you listened and read, the latest first, 100 at a time.
#[utoipa::path(get, path = "/sessions", tag = "stats", params(SessionsQuery),
    responses((status = 200, body = [Session])))]
async fn sessions(
    State(app): Shared,
    Extension(user): Extension<User>,
    Params(query): Params<SessionsQuery>,
) -> Result<Json<Vec<Session>>> {
    let sessions = app
        .db()
        .sessions(&user.name, query.book.as_deref(), query.before)?;
    Ok(Json(sessions))
}

/// Say that you listened or read for a while. The id is a UUID the client makes up.
/// Send it again with the same id as the session goes on.
#[utoipa::path(put, path = "/sessions/{id}", tag = "stats", params(("id" = String, Path)),
    request_body = SessionUpdate, responses((status = 204), (status = 404, body = ErrorBody),
    (status = 422, body = ErrorBody)))]
async fn set_session(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Body(update): Body<SessionUpdate>,
) -> Result<StatusCode> {
    let id = own_id(&id)?;
    let result = app
        .db()
        .set_session(&user.name, &user.device, &id, &update, Timestamp::now());
    answer(result)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Delete a session, such as one that ran while you slept.
#[utoipa::path(delete, path = "/sessions/{id}", tag = "stats", params(("id" = String, Path)),
    responses((status = 204), (status = 404, body = ErrorBody)))]
async fn delete_session(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<StatusCode> {
    if app.db().delete_session(&user.name, &own_id(&id)?)? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Error::not_found())
    }
}

#[derive(Deserialize, IntoParams)]
struct StatsQuery {
    /// The first day, such as `2027-01-01`. From the start when left out.
    #[param(value_type = Option<String>, format = Date)]
    from: Option<jiff::civil::Date>,
    /// The last day, included.
    #[param(value_type = Option<String>, format = Date)]
    to: Option<jiff::civil::Date>,
    /// Where days start and end, such as `America/New_York`. UTC when left out.
    tz: Option<String>,
}

/// Your time added up, by day and by book, with streaks.
#[utoipa::path(get, path = "/stats", tag = "stats", params(StatsQuery),
    responses((status = 200, body = Stats), (status = 422, body = ErrorBody)))]
async fn stats(
    State(app): Shared,
    Extension(user): Extension<User>,
    Params(query): Params<StatsQuery>,
) -> Result<Json<Stats>> {
    let zone = query.tz.as_deref().unwrap_or("UTC");
    let zone = jiff::tz::TimeZone::get(zone).map_err(|_| {
        Error::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("there's no time zone {zone:?}"),
        )
    })?;
    let stats = app
        .db()
        .stats(&user.name, query.from, query.to, &zone, Timestamp::now())?;
    Ok(Json(stats))
}

/// The library for uploads, for someone who may add to it.
fn uploads<'a>(app: &'a App, user: &User) -> Result<&'a Uploads> {
    admin(user)?;
    app.uploads.as_ref().ok_or_else(|| {
        Error::new(
            StatusCode::FORBIDDEN,
            "uploads are turned off on this server",
        )
    })
}

/// Uploads that aren't finished. Admins only.
#[utoipa::path(get, path = "/uploads", tag = "uploads", responses((status = 200, body = [Upload])))]
async fn list_uploads(
    State(app): Shared,
    Extension(user): Extension<User>,
) -> Result<Json<Vec<Upload>>> {
    Ok(Json(uploads(&app, &user)?.list()?))
}

/// Start adding a book: say what its files are, then send each, then finish.
/// Admins only.
#[utoipa::path(post, path = "/uploads", tag = "uploads", request_body = UploadRequest,
    responses((status = 200, body = Upload), (status = 403, body = ErrorBody), (status = 422, body = ErrorBody)))]
async fn start_upload(
    State(app): Shared,
    Extension(user): Extension<User>,
    Body(request): Body<UploadRequest>,
) -> Result<Json<Upload>> {
    let uploads = uploads(&app, &user)?;
    let known = app.db().on_disk()?;
    Ok(Json(answer(uploads.start(request, &known))?))
}

/// How much of an upload has arrived. Admins only.
#[utoipa::path(get, path = "/uploads/{id}", tag = "uploads", params(("id" = String, Path)),
    responses((status = 200, body = Upload), (status = 404, body = ErrorBody)))]
async fn upload(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<Json<Upload>> {
    Ok(Json(answer(uploads(&app, &user)?.get(&id))?))
}

#[derive(Deserialize, IntoParams)]
struct OffsetQuery {
    /// Where in the file this starts, to go on after it was cut off: its `received`.
    #[serde(default)]
    offset: u64,
}

/// The longest to wait for more of a body.
const SILENCE: Duration = Duration::from_secs(60);
/// The largest body, except for files.
const LARGEST_BODY: usize = 1024 * 1024;

/// Send a file, by its index, or the rest of one. What arrives is kept if it's cut
/// off. Admins only.
#[utoipa::path(put, path = "/uploads/{id}/files/{index}", tag = "uploads",
    params(("id" = String, Path), ("index" = usize, Path), OffsetQuery),
    request_body(content = [u8], content_type = "application/octet-stream"),
    responses((status = 200, body = Upload), (status = 409, body = ErrorBody), (status = 413, body = ErrorBody),
    (status = 507, body = ErrorBody, description = "The library is full")))]
async fn upload_file(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path((id, index)): Path<(String, usize)>,
    Params(query): Params<OffsetQuery>,
    request: Request,
) -> Result<Json<Upload>> {
    let uploads = uploads(&app, &user)?;
    let (file, mut left) = answer(uploads.open(&id, index, query.offset))?;
    let mut file = tokio::fs::File::from_std(file);
    let full = |e: std::io::Error| {
        if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded) {
            Error::new(
                StatusCode::INSUFFICIENT_STORAGE,
                "there's no room left in the library",
            )
        } else {
            Error::from(e)
        }
    };
    let mut body = request.into_body().into_data_stream();
    // An error here is a connection that was lost.
    // So is one that's silent: the file is locked until this ends.
    while let Ok(Some(Ok(chunk))) = tokio::time::timeout(SILENCE, body.next()).await {
        let size = chunk.len() as u64;
        if size > left {
            file.set_len(query.offset).await?;
            return Err(Error::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "that's more than its size",
            ));
        }
        file.write_all(&chunk).await.map_err(full)?;
        left -= size;
    }
    file.flush().await.map_err(full)?;
    Ok(Json(answer(uploads.get(&id))?))
}

/// Put an upload in the library, and get its book. If something about it is wrong,
/// it stays, to be deleted or finished later. Admins only.
#[utoipa::path(post, path = "/uploads/{id}/finish", tag = "uploads", params(("id" = String, Path)),
    responses((status = 200, body = Book), (status = 404, body = ErrorBody), (status = 409, body = ErrorBody),
    (status = 422, body = ErrorBody)))]
async fn finish_upload(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<Json<Book>> {
    uploads(&app, &user)?;
    // On its own, so that a client that's gone can't stop it halfway.
    let worker = app.clone();
    let work = tokio::spawn(async move { crate::uploads::finish(&worker, &id).await });
    let book = answer(work.await?)?;
    changed(&app, &user, &book)
}

/// Give up on an upload. They go by themselves after a week, too. Admins only.
#[utoipa::path(delete, path = "/uploads/{id}", tag = "uploads", params(("id" = String, Path)),
    responses((status = 204), (status = 404, body = ErrorBody)))]
async fn delete_upload(
    State(app): Shared,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> Result<StatusCode> {
    if uploads(&app, &user)?.delete(&id)? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(Error::not_found())
    }
}

#[derive(Deserialize, IntoParams)]
struct ChangesQuery {
    /// `next` from the last answer, or 0 for everything.
    #[serde(default)]
    since: i64,
}

/// What changed since last time: enough to keep a copy of the library and your
/// progress. If `next` is below `since`, the server went back to a backup: start
/// over from 0.
#[utoipa::path(get, path = "/changes", tag = "progress", params(ChangesQuery),
    responses((status = 200, body = Changes)))]
async fn changes(
    State(app): Shared,
    Extension(user): Extension<User>,
    Params(query): Params<ChangesQuery>,
) -> Result<Json<Changes>> {
    Ok(Json(app.db().changes(&user.name, query.since)?))
}

/// A stream of server-sent events, one with the newest `seq` right away and after
/// every change. Ask `/changes` for what it was.
#[utoipa::path(get, path = "/events", tag = "progress",
    responses((status = 200, content_type = "text/event-stream", body = String)))]
async fn events(State(app): Shared) -> Sse<impl Stream<Item = Result<sse::Event, Infallible>>> {
    let changes = WatchStream::new(app.changes()).take_while(|seq| *seq >= 0);
    let events = changes.map(|seq| Ok(sse::Event::default().data(seq.to_string())));
    Sse::new(events).keep_alive(sse::KeepAlive::default())
}

/// This description.
#[utoipa::path(get, path = "/openapi.json", tag = "server", responses((status = 200)))]
async fn openapi() -> impl IntoResponse {
    static SPEC: LazyLock<String> = LazyLock::new(|| spec().to_json().unwrap_or_default());
    ([(header::CONTENT_TYPE, "application/json")], SPEC.as_str())
}

fn public_routes() -> OpenApiRouter<Arc<App>> {
    OpenApiRouter::new()
        .routes(routes!(pair))
        .routes(routes!(poll))
        .routes(routes!(openapi))
        .layer(RequestBodyTimeoutLayer::new(SILENCE))
        // A device's name.
        .layer(DefaultBodyLimit::max(16 * 1024))
}

/// The routes that need to know who's asking.
fn user_routes() -> OpenApiRouter<Arc<App>> {
    OpenApiRouter::new()
        .routes(routes!(me))
        .routes(routes!(pairings))
        .routes(routes!(approve, refuse))
        .routes(routes!(devices))
        .routes(routes!(remove_device))
        .routes(routes!(status))
        .routes(routes!(scan))
        .routes(routes!(books))
        .routes(routes!(series))
        .routes(routes!(authors))
        .routes(routes!(narrators))
        .routes(routes!(genres))
        .routes(routes!(book, edit))
        .routes(routes!(set_chapters, reset_chapters))
        .routes(routes!(merge))
        .routes(routes!(split))
        .routes(routes!(matches))
        .routes(routes!(take_match))
        .routes(routes!(place))
        .routes(routes!(add_place, clear_places))
        .routes(routes!(all_progress))
        .routes(routes!(set_progress, clear_progress))
        .routes(routes!(history))
        .routes(routes!(all_annotations))
        .routes(routes!(annotations))
        .routes(routes!(set_annotation, delete_annotation))
        .routes(routes!(collections))
        .routes(routes!(collection, set_collection, delete_collection))
        .routes(routes!(sessions))
        .routes(routes!(set_session, delete_session))
        .routes(routes!(stats))
        .routes(routes!(list_uploads, start_upload))
        .routes(routes!(upload, delete_upload))
        .routes(routes!(finish_upload))
        .routes(routes!(changes))
        .layer(CompressionLayer::new())
        // Not compressed: files are already, and events have to go out at once.
        .routes(routes!(cover, reset_cover))
        .routes(routes!(set_cover).layer(DefaultBodyLimit::max(
            usize::try_from(LARGEST_COVER).unwrap_or(usize::MAX),
        )))
        .routes(routes!(audio))
        .routes(routes!(upload_file))
        .routes(routes!(text))
        .routes(routes!(events))
        .layer(RequestBodyTimeoutLayer::new(SILENCE))
        .layer(DefaultBodyLimit::max(LARGEST_BODY))
}

pub fn spec() -> utoipa::openapi::OpenApi {
    use utoipa::openapi::security::{
        HttpAuthScheme, HttpBuilder, SecurityRequirement, SecurityScheme,
    };

    let mut users = user_routes().into_openapi();
    for path in users.paths.paths.values_mut() {
        let all = [
            &mut path.get,
            &mut path.put,
            &mut path.post,
            &mut path.delete,
            &mut path.patch,
        ];
        for operation in all.into_iter().flatten() {
            operation.security = Some(vec![SecurityRequirement::new(
                "token",
                Vec::<String>::new(),
            )]);
        }
    }
    let mut spec = OpenApiRouter::<Arc<App>>::new()
        .routes(routes!(health))
        .nest(
            "/api/v1",
            public_routes().merge(OpenApiRouter::with_openapi(users)),
        )
        .into_openapi();
    spec.info.title = "Play by Play".to_owned();
    // The API's version, not the server's.
    spec.info.version = "1".to_owned();
    spec.info.description = Some(
        "An audiobook and ebook server that keeps one place in both. Errors are an `ErrorBody`."
            .to_owned(),
    );
    spec.info.license = None;
    spec.info.contact = None;
    let scheme = HttpBuilder::new()
        .scheme(HttpAuthScheme::Bearer)
        .description(Some(format!(
            "A device's token. GET requests can send it in a `{COOKIE}` cookie instead, for media players."
        )))
        .build();
    spec.components
        .get_or_insert_default()
        .security_schemes
        .insert("token".to_owned(), SecurityScheme::Http(scheme).into());
    spec
}

/// The server's routes.
pub fn router(app: &Arc<App>) -> Router {
    let users = user_routes().layer(middleware::from_fn_with_state(app.clone(), authenticate));
    let (router, _) = OpenApiRouter::new()
        .routes(routes!(health))
        .nest("/api/v1", public_routes().merge(users))
        .split_for_parts();
    router
        .fallback(|| async { Error::not_found() })
        .layer(middleware::from_fn(harden))
        .with_state(app.clone())
}

/// The same routes for `pbp`, which is always an admin. What's about
/// someone's own progress is empty.
pub fn control_routes(app: &Arc<App>) -> Router {
    let control = User {
        name: String::new(),
        admin: true,
        device: "pbp".to_owned(),
    };
    let (router, _) = OpenApiRouter::new()
        .nest("/api/v1", user_routes().layer(Extension(control)))
        .split_for_parts();
    router.with_state(app.clone())
}

/// Adds a device without pairing, and returns its token.
pub fn add_device(app: &App, name: &str, user: Option<&str>) -> Result<NewDevice> {
    let user = device_user(app, user)?;
    let name = pairing::device_name(name).ok_or_else(|| {
        Error::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a device needs a name of 1 to 40 characters",
        )
    })?;
    let token = pairing::new_token();
    app.db()
        .add_device(&user, &name, &pairing::hash(&token), Timestamp::now())?;
    Ok(NewDevice { name, user, token })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHECKED_IN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/openapi.json");

    /// Compared as values, so the formatter can lay it out its own way.
    /// `just openapi` rewrites it.
    #[test]
    fn the_checked_in_description_is_current() {
        let current = serde_json::to_value(spec()).unwrap();
        if std::env::var_os("UPDATE_OPENAPI").is_some() {
            std::fs::write(CHECKED_IN, format!("{current:#}\n")).unwrap();
        }
        let checked_in = std::fs::read_to_string(CHECKED_IN).unwrap_or_default();
        let checked_in: serde_json::Value = serde_json::from_str(&checked_in).unwrap_or_default();
        assert!(
            checked_in == current,
            "docs/openapi.json is out of date: run `just openapi`"
        );
    }

    #[test]
    fn only_a_proxys_word_is_taken() {
        let peer = Some(IpAddr::from([127, 0, 0, 1]));
        let mut headers = HeaderMap::new();
        assert_eq!(client(true, peer, &headers), peer);
        headers.append("x-forwarded-for", "1.1.1.1, 2.2.2.2".parse().unwrap());
        assert_eq!(client(false, peer, &headers), peer);
        assert_eq!(client(true, peer, &headers), Some([2, 2, 2, 2].into()));
        headers.append("x-forwarded-for", "3.3.3.3".parse().unwrap());
        assert_eq!(client(true, peer, &headers), Some([3, 3, 3, 3].into()));
    }

    #[test]
    fn tokens_come_in_a_header_or_a_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "a=b; play_by_play_token=abc".parse().unwrap(),
        );
        assert_eq!(token(&headers, &Method::GET).as_deref(), Some("abc"));
        assert_eq!(token(&headers, &Method::PUT), None);
        headers.insert(header::AUTHORIZATION, "Bearer def".parse().unwrap());
        assert_eq!(token(&headers, &Method::PUT).as_deref(), Some("def"));
    }
}
