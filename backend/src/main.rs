use actix_web::error::ErrorInternalServerError;
use actix_web::{App, Error, get};
use actix_web::{HttpServer, Responder, web};
use anyhow::Result;
use model::soundcloud::SoundcloudFeed;
use model::youtube::YoutubeFeed;
use reqwest::Client;
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use util::db::{self as venox_db, get_youtube_feeds_from_db};

mod gallery;
mod model;
mod util;

const PORT: u16 = 9999;

// Venox Arts. (TinyVenox, UC3Olgcd6HHw1XSfnqKAqm9g, was dropped from the site.)
const VENOX_YT_ACCOUNT_IDS: [&str; 1] = ["UCh8XttfpNZxg2Q27iZ8DXcg"];

const VENOX_SOUNDCLOUD_ID: &str = "001310885850";

#[derive(Clone)]
struct AppState {
    connection: Arc<Mutex<Connection>>,
    sc_data: Arc<RwLock<Option<SoundcloudFeed>>>,
    yt_data: Arc<RwLock<HashMap<&'static str, YoutubeFeed>>>,
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let client: Client = Client::builder()
        // never let an upstream fetch hang forever while we hold locks
        .timeout(Duration::from_secs(20))
        .build()
        .expect("reqwest client");
    // DATA_DIR holds the database and the mirrored gallery images; mount it
    // as a volume so neither is lost when the container is rebuilt
    let data_dir = PathBuf::from(std::env::var("DATA_DIR").unwrap_or_else(|_| ".".into()));
    let gallery_dir = data_dir.join("gallery");
    std::fs::create_dir_all(&gallery_dir)?;
    let connection: Connection = Connection::open(data_dir.join("channels_info.db"))
        .expect("couldn't connect to database");
    venox_db::initialize_soundcloud_db(&connection).expect("initialize database");
    venox_db::initialize_youtube_db(&connection).expect("initialize database");
    gallery::initialize_gallery_db(&connection).expect("initialize database");
    let data = AppState {
        connection: Arc::new(Mutex::new(connection)),
        sc_data: Arc::new(RwLock::new(None)),
        yt_data: Arc::new(RwLock::new(HashMap::new())),
    };

    gallery::spawn_sync(client.clone(), data.connection.clone(), gallery_dir.clone());

    let mut store_interval = tokio::time::interval(Duration::from_secs(60));

    let connection = data.connection.clone();
    let sc_data = data.sc_data.clone();
    let yt_data = data.yt_data.clone();
    tokio::spawn(async move {
        loop {
            store_interval.tick().await;
            println!("fetched new database data");

            for account_id in VENOX_YT_ACCOUNT_IDS.iter() {
                if let Ok(response) = YoutubeFeed::get_content_from_id(account_id, &client).await {
                    // Drop the connection guard before taking yt_data.write()
                    // (handler may hold yt_data.read() while waiting for the
                    // connection — holding both here deadlocks the server).
                    {
                        let connection = connection.lock().await;
                        venox_db::insert_youtube_feed(&connection, &response)
                            .expect("insert new data into youtube feed");
                    }

                    let mut yt_data = yt_data.write().await;
                    yt_data.insert(account_id, response);
                }
            }

            if let Ok(response) =
                SoundcloudFeed::get_content_from_id(VENOX_SOUNDCLOUD_ID, &client).await
            {
                {
                    let connection = connection.lock().await;
                    venox_db::insert_soundcloud_feed(&connection, &response)
                        .expect("insert new data into soundcloud database");
                }
                let mut sc_data = sc_data.write().await;
                sc_data.replace(response);
            }
        }
    });

    println!("opening server on port {PORT}");
    HttpServer::new(move || {
        App::new()
            .app_data(web::Data::new(data.clone()))
            .service(venox_accounts)
            .service(soundcloud_data)
            .service(gallery_groups)
            .service(
                actix_files::Files::new("/gallery/files", &gallery_dir)
                    .use_etag(true)
                    .use_last_modified(true),
            )
    })
    .bind(("0.0.0.0", PORT))?
    .run()
    .await
}

#[get("/youtube_videos")]
async fn venox_accounts(data: web::Data<AppState>) -> Result<impl Responder, Error> {
    // Scope the read guard: never hold it while acquiring the connection
    // mutex below, or we deadlock against the refresh loop (which holds the
    // connection while taking yt_data.write()).
    {
        let yt_data = data.yt_data.read().await;
        if !yt_data.is_empty() {
            return Ok(web::Json(serde_json::to_value(
                &*yt_data.values().collect::<Vec<&YoutubeFeed>>(),
            )?));
        }
    }

    let connection = data.connection.lock().await;
    let feeds = get_youtube_feeds_from_db(&connection, VENOX_YT_ACCOUNT_IDS.to_vec())
        .map_err(map_db_err)?;
    Ok(web::Json(serde_json::to_value(&feeds)?))
}

#[get("/soundcloud_data")]
async fn soundcloud_data(data: web::Data<AppState>) -> Result<impl Responder, Error> {
    if let Some(sc_data) = data.sc_data.read().await.as_ref() {
        return Ok(web::Json(serde_json::to_value(sc_data)?));
    }

    let connection = data.connection.lock().await;
    let feed = venox_db::get_soundcloud_feeds_from_db(&connection, vec![VENOX_SOUNDCLOUD_ID])
        .map_err(map_db_err)?
        .into_iter()
        .next();
    Ok(web::Json(serde_json::to_value(feed)?))
}

#[get("/gallery")]
async fn gallery_groups(data: web::Data<AppState>) -> Result<impl Responder, Error> {
    let connection = data.connection.lock().await;
    // the frontend reaches the backend through nginx's /api/ prefix
    let groups = gallery::get_gallery(&connection, "/api/gallery/files/").map_err(map_db_err)?;
    Ok(web::Json(serde_json::to_value(&groups)?))
}

pub fn map_db_err(e: impl std::fmt::Debug) -> Error {
    eprintln!("Database error: {e:#?}");
    ErrorInternalServerError("Database Error")
}
