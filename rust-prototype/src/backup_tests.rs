use super::*;
use axum::{body::to_bytes, http::Request, Router};
use tower::ServiceExt;

const PASSWORD: &str = "fixture-not-a-real-password";

async fn post(app: &Router, url: &str, cookie: &str, payload: Value, status: StatusCode) -> Response {
    let req = Request::post(url)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload.to_string())).unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), status, "{url}");
    response
}

async fn json_body(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap()
}

async fn login(app: &Router) -> String {
    let response = post(app, "/api/login", "", json!({"password": PASSWORD}), StatusCode::OK).await;
    response.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string()
}

fn setup(db: &Path) -> Connection {
    crate::db_init::initialize(db).unwrap();
    let conn = Connection::open(db).unwrap();
    let (salt,hash) = crate::auth::hash_password(PASSWORD).unwrap();
    conn.execute("INSERT INTO admin_account(id,salt,password_hash) VALUES(1,?,?)", [salt,hash]).unwrap();
    conn.execute_batch("INSERT INTO settings VALUES('retention_days','30');
        INSERT INTO rooms(id,building,name,created_at) VALUES(1,'A','101','2000-01-01T00:00:00+00:00');
        INSERT INTO readings(room_id,value,source,observed_at) VALUES(1,21,'manual','2000-01-01T00:00:00+00:00');
        INSERT INTO sensor_devices(id,name,room_id,enrollment_until,hardware_id,token_hash,config,created_at)
        VALUES('s','sensor',1,0,'board','stub','{}','2000-01-01T00:00:00+00:00');
        INSERT INTO sensor_boot_debug VALUES('s','cmd',300,1,1,1,NULL);
        INSERT INTO sensor_records VALUES
        ('s',1,1,NULL,1,'a',1,'unknown',21,NULL,3300,30,'','fp1'),
        ('s',2,1,1,2000000000,'a',1,'ok',22,NULL,3300,30,'','fp2'),
        ('s',3,1,NULL,4102444800,'a',1,'ok',22,NULL,3300,30,'','fp3');").unwrap();
    conn
}

fn scalar(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[tokio::test]
async fn restore_and_prune_through_live_routes() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("live.sqlite3");
    let conn = setup(&db);
    let app = crate::offline_http::build_live_router(db.clone(), "local-test-key-for-a-disposable-database", None);
    let cookie = login(&app).await;
    let created = json_body(post(&app, "/api/backups", &cookie, json!({}), StatusCode::OK).await).await;
    let name = created["name"].as_str().unwrap();
    let folder = backup_dir(&db).unwrap();
    let image = folder.join(name);
    // A backup created before the patch can still contain v13 epoch-text dates.
    Connection::open(&image).unwrap().execute(
        "UPDATE app_state SET value='1767830400' WHERE key='binding_history_since'", [],
    ).unwrap();
    let original = fs::read(&image).unwrap();

    let result = json_body(post(&app, "/api/maintenance/prune", &cookie,
        json!({"password":PASSWORD}), StatusCode::OK).await).await;
    assert_eq!(result["deleted"], 1);
    assert_eq!(result["sensor_records"], 2);
    assert_eq!(scalar(&conn, "SELECT COUNT(*) FROM sensor_record_receipts"), 2);
    assert_eq!(scalar(&conn, "SELECT seq FROM sensor_records"), 3);

    let payload = json!({"password":PASSWORD,"name":name});
    let restore = "/api/backups/restore";
    Connection::open(&image).unwrap().execute_batch("PRAGMA user_version=999").unwrap();
    post(&app, restore, &cookie, payload.clone(), StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(scalar(&conn, "SELECT count(*) FROM readings"), 0);
    fs::write(&image, &original).unwrap();
    Connection::open(&image).unwrap().execute_batch("DROP TABLE sensor_record_receipts").unwrap();
    post(&app, restore, &cookie, payload.clone(), StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(scalar(&conn, "SELECT count(*) FROM readings"), 0);
    fs::write(&image, &original).unwrap();
    let result = post(&app, restore, &cookie, payload, StatusCode::OK).await;
    assert!(result.headers()[header::SET_COOKIE].to_str().unwrap().contains("Max-Age=0"));
    let result = json_body(result).await;
    assert_eq!(result["relogin_required"], true);
    let safety = folder.join(result["safety_backup"].as_str().unwrap());
    inspect(&safety).unwrap();
    assert_eq!(scalar(&Connection::open(safety).unwrap(), "SELECT COUNT(*) FROM readings"), 0);
    assert_eq!(scalar(&conn, "SELECT count(*) FROM readings"), 1);
    assert_eq!(scalar(&conn, "SELECT session_epoch FROM admin_account"), 2);
    assert_eq!(scalar(&conn, "SELECT restore_pending + config_restore_pending FROM sensor_devices"), 2);
    assert_eq!(scalar(&conn, "SELECT count(*) FROM sensor_boot_debug"), 0);
    let history_since: String = conn.query_row(
        "SELECT value FROM app_state WHERE key='binding_history_since'", [], |r| r.get(0),
    ).unwrap();
    assert_eq!(history_since, "2026-01-08T00:00:00+00:00");
    assert_eq!(fs::read(image).unwrap(), original);
    post(&app, "/api/backups", &cookie, json!({}), StatusCode::UNAUTHORIZED).await;
    let fresh = login(&app).await;
    post(&app, "/api/backups", &fresh, json!({}), StatusCode::OK).await;
}

#[test]
fn failed_auto_backup_retries_and_rotates_each_kind_independently() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("live.sqlite3");
    crate::db_init::initialize(&db).unwrap();
    let folder = backup_dir(&db).unwrap();
    assert!(rotate(&db, 1, 1).is_err());
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    let conn = setup(&db);
    let update = format!("pre-update-20251205T120000Z-{}.sqlite3", "a".repeat(40));
    let older = update.replace("120000", "110000");
    for filename in [&older, &update] {
        publish_backup(&db, &folder.join(filename), false).unwrap();
    }
    fs::write(folder.join("pre-update-not-a-backup.sqlite3"), b"keep").unwrap();
    rotate(&db, 1, 1).unwrap();
    rotate(&db, 1, 1).unwrap();
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 3);
    assert!(folder.join(update).is_file());
    assert!(!folder.join(older).exists());
    let auto = fs::read_dir(folder).unwrap().flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("termokontur-auto-")).unwrap();
    assert!(auto.file_name().to_string_lossy().contains("Z-"));
    inspect(&auto.path()).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=OFF; DELETE FROM rooms").unwrap();
    let bad = tmp.path().join("bad.sqlite3");
    copy_database(&db, &bad).unwrap();
    assert!(inspect(&bad).is_err());
}
