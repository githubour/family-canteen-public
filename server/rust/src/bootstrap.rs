//! 部署前置的 Rust 实现：顺序迁移 + 空库种子 + 每日一致性快照。
//! 迁移 SQL 来自 bootstrap/migrations.json（由 migrations.ts 的 DDL 生成，不含私有数据）；
//! 种子数据由 build.rs 在构建时从私有 TS 种子文件导出到 OUT_DIR（不入库、不进公开仓）。

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use serde_json::Value;

const MIGRATIONS_JSON: &str = include_str!("../bootstrap/migrations.json");
const SEED_JSON: &str = include_str!(concat!(env!("OUT_DIR"), "/seed.json"));

#[derive(serde::Deserialize)]
struct Migration {
    version: i64,
    sql: String,
    #[serde(default)]
    #[allow(dead_code)]
    name: String,
    #[serde(default)]
    #[serde(rename = "foreignKeys")]
    foreign_keys: Option<String>,
}

pub fn run_migrations(conn: &mut Connection) -> Result<usize, String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (
           version INTEGER PRIMARY KEY,
           applied_at TEXT NOT NULL DEFAULT (datetime('now','localtime'))
         );",
    )
    .map_err(|e| e.to_string())?;
    let current: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let migrations: Vec<Migration> =
        serde_json::from_str(MIGRATIONS_JSON).map_err(|e| e.to_string())?;
    // migrations.ts 的 v10 / v13 / v16 / v21 除 DDL 外还有参数化数据回填（由 SEED_DISHES
    // 生成）；migrations.json 只含 DDL，所以这里用同一份构建期种子 JSON 复刻回填，
    // 否则旧库升到 v28 后会留下空 steps / 旧 emoji / 空 meal_types / 全 required=1。
    let seed: Value = serde_json::from_str(SEED_JSON).map_err(|e| e.to_string())?;
    let mut applied = 0;
    for migration in migrations {
        if migration.version <= current {
            continue;
        }
        let foreign_keys_off = migration.foreign_keys.as_deref() == Some("off");
        if foreign_keys_off {
            conn.execute_batch("PRAGMA foreign_keys = OFF")
                .map_err(|e| e.to_string())?;
        }
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        if !migration.sql.trim().is_empty() {
            tx.execute_batch(&migration.sql)
                .map_err(|e| e.to_string())?;
        }
        backfill_migration(&tx, migration.version, &seed)?;
        tx.execute(
            "INSERT INTO schema_version (version) VALUES (?)",
            [migration.version],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        if foreign_keys_off {
            conn.execute_batch("PRAGMA foreign_keys = ON")
                .map_err(|e| e.to_string())?;
        }
        applied += 1;
    }
    Ok(applied)
}

/// 复刻 migrations.ts 里四条带 `statements` 的迁移。规则逐条对齐 Node：
/// - v10：只回填空 steps 的同名菜；
/// - v13：同名菜的 emoji 无条件覆盖（种子 emoji 没有编辑入口）；
/// - v16：只回填空 meal_types 的同名菜（用户标过的不覆盖）；
/// - v21：只把仍是默认 required=1 的「菜名 + 可选食材名」改成 0。
fn backfill_migration(conn: &Connection, version: i64, seed: &Value) -> Result<(), String> {
    if !matches!(version, 10 | 13 | 16 | 21) {
        return Ok(());
    }
    let dishes = js_array(seed.get("dishes"));
    if dishes.is_empty() {
        return Err(format!(
            "种子数据为空，无法执行 v{version} 的数据回填（构建时 npx tsx 导出 seed.json 失败？）"
        ));
    }
    for dish in dishes {
        let name = js_string(dish.get("name"));
        if name.is_empty() {
            continue;
        }
        match version {
            10 => {
                let steps: Vec<String> = js_array(dish.get("steps"))
                    .iter()
                    .map(|s| js_string(Some(s)))
                    .collect();
                if steps.is_empty() {
                    continue;
                }
                conn.execute(
                    "UPDATE dishes SET steps = ? WHERE name = ? AND steps = ''",
                    params![steps.join("\n"), &name],
                )
                .map_err(|e| e.to_string())?;
            }
            13 => {
                conn.execute(
                    "UPDATE dishes SET emoji = ? WHERE name = ?",
                    params![js_string(dish.get("emoji")), &name],
                )
                .map_err(|e| e.to_string())?;
            }
            16 => {
                let meal_types = js_array(dish.get("mealTypes"));
                if meal_types.is_empty() {
                    continue;
                }
                conn.execute(
                    "UPDATE dishes SET meal_types = ? WHERE name = ? AND meal_types = '[]'",
                    params![Value::Array(meal_types).to_string(), &name],
                )
                .map_err(|e| e.to_string())?;
            }
            21 => {
                for optional in js_array(dish.get("optionals")) {
                    conn.execute(
                        "UPDATE dish_ingredients SET required = 0
                          WHERE required = 1
                            AND dish_id = (SELECT id FROM dishes WHERE name = ?1)
                            AND ingredient_id = (SELECT id FROM ingredients WHERE name = ?2)",
                        params![&name, js_string(Some(&optional))],
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn js_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn js_number(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn js_i64(v: Option<&Value>) -> i64 {
    js_number(v) as i64
}

fn js_array(v: Option<&Value>) -> Vec<Value> {
    v.and_then(|x| x.as_array()).cloned().unwrap_or_default()
}

pub fn seed_if_empty(conn: &mut Connection) -> Result<(), String> {
    let members: i64 = conn
        .query_row("SELECT COUNT(*) FROM members", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if members > 0 {
        return Ok(());
    }
    let seed: Value = serde_json::from_str(SEED_JSON).map_err(|e| e.to_string())?;
    let dishes = js_array(seed.get("dishes"));
    if dishes.is_empty() {
        return Err(
            "种子菜品为空：构建时 seed.json 未生成（npx tsx 导出失败？），拒绝建出空菜单"
                .to_string(),
        );
    }
    let tx = conn.transaction().map_err(|e| e.to_string())?;

    for (key, value) in [
        ("cutoff.breakfast", "08:00"),
        ("cutoff.lunch", "10:30"),
        ("cutoff.dinner", "16:30"),
        ("default.headcount", "3"),
        ("notify.enabled", "false"),
        ("away.breakfast", ""),
        ("away.lunch", "1,2,3,4,5"),
        ("away.dinner", ""),
    ] {
        tx.execute(
            "INSERT INTO settings (key, value) VALUES (?, ?)",
            params![key, value],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.execute(
        "INSERT INTO members (name, avatar, color, role, dislikes, sort_order) VALUES ('成员一','👨‍🍳','#FF6B35','admin','[]',1)",
        [],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT INTO members (name, avatar, color, role, dislikes, sort_order) VALUES ('成员二','👩‍🍳','#F472B6','diner','[]',0)",
        [],
    )
    .map_err(|e| e.to_string())?;

    for item in js_array(seed.get("ingredients")) {
        let name = js_string(item.get("name"));
        if name.is_empty() {
            continue;
        }
        tx.execute(
            "INSERT OR IGNORE INTO ingredients
               (name, category, unit, buy_unit, buy_factor, is_pantry, kcal, protein, fat, carb, sodium, fiber, price_per_100g, nutrition_source)
             VALUES (?, ?, 'g', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'seed')",
            params![
                name,
                js_string(item.get("category")),
                {
                    let u = js_string(item.get("buyUnit"));
                    if u.is_empty() { "g".to_string() } else { u }
                },
                {
                    let f = js_number(item.get("buyFactor"));
                    if f == 0.0 { 1.0 } else { f }
                },
                if item.get("pantry").and_then(|v| v.as_bool()).unwrap_or(false) { 1 } else { 0 },
                js_number(item.get("kcal")),
                js_number(item.get("protein")),
                js_number(item.get("fat")),
                js_number(item.get("carb")),
                js_number(item.get("sodium")),
                js_number(item.get("fiber")),
                item.get("price").and_then(|v| v.as_f64()),
            ],
        )
        .map_err(|e| e.to_string())?;
    }

    for dish in dishes {
        let name = js_string(dish.get("name"));
        if name.is_empty() {
            continue;
        }
        let tags: Vec<String> = js_array(dish.get("tags"))
            .iter()
            .map(|t| js_string(Some(t)))
            .collect();
        let meal_types: Vec<String> = js_array(dish.get("mealTypes"))
            .iter()
            .map(|m| js_string(Some(m)))
            .collect();
        let steps: Vec<String> = js_array(dish.get("steps"))
            .iter()
            .map(|s| js_string(Some(s)))
            .collect();
        let optionals: Vec<String> = js_array(dish.get("optionals"))
            .iter()
            .map(|o| js_string(Some(o)))
            .collect();
        tx.execute(
            "INSERT OR IGNORE INTO dishes
               (name, category, spicy, tags, cook_minutes, difficulty, base_servings, emoji, description,
                is_fried, active, season_months, hide_until, steps, image_url, meal_types)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, '[]', '', ?, '', ?)",
            params![
                name,
                js_string(dish.get("category")),
                js_i64(dish.get("spicy")),
                Value::Array(tags.iter().map(|t| Value::String(t.clone())).collect()).to_string(),
                js_i64(dish.get("minutes")),
                js_i64(dish.get("difficulty")),
                js_i64(dish.get("baseServings")),
                js_string(dish.get("emoji")),
                js_string(dish.get("description")),
                if dish.get("fried").and_then(|v| v.as_bool()).unwrap_or(false) { 1 } else { 0 },
                steps.join("\n"),
                Value::Array(meal_types.iter().map(|m| Value::String(m.clone())).collect()).to_string(),
            ],
        )
        .map_err(|e| e.to_string())?;
        let dish_id: i64 = tx
            .query_row("SELECT id FROM dishes WHERE name = ?", [&name], |r| {
                r.get(0)
            })
            .map_err(|e| e.to_string())?;
        for entry in js_array(dish.get("ingredients")) {
            let ingredient_name = entry
                .get(0)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let amount = entry.get(1).and_then(|v| v.as_f64()).unwrap_or(0.0);
            let ingredient_id: Option<i64> = tx
                .query_row(
                    "SELECT id FROM ingredients WHERE name = ?",
                    [&ingredient_name],
                    |r| r.get(0),
                )
                .ok();
            if let Some(id) = ingredient_id {
                let required = if optionals.contains(&ingredient_name) {
                    0
                } else {
                    1
                };
                tx.execute(
                    "INSERT OR IGNORE INTO dish_ingredients
                       (dish_id, ingredient_id, amount, unit, note, required) VALUES (?, ?, ?, 'g', NULL, ?)",
                    params![dish_id, id, amount, required],
                )
                .map_err(|e| e.to_string())?;
            }
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

/// 初始化一个全新库：PRAGMA → 迁移 → 种子。供 `--init-db <path>` 与启动前置共用。
pub fn init_db(path: &Path) -> Result<(), String> {
    let mut conn = Connection::open(path).map_err(|e| e.to_string())?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON;",
    )
    .map_err(|e| e.to_string())?;
    run_migrations(&mut conn)?;
    seed_if_empty(&mut conn)?;
    Ok(())
}

/// 每日一致性快照：VACUUM INTO + uploads 镜像 + 保留期清理。对应 autoBackupService.ts。
pub fn run_backup(
    db_path: &Path,
    uploads: &Path,
) -> Result<(Option<PathBuf>, Option<PathBuf>), String> {
    let dir = db_path
        .parent()
        .map(|p| p.join("auto-backup"))
        .ok_or("无法确定备份目录")?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // 上一轮若在复制中途崩溃，会留下 .mealtime-*.tmp-*；先清掉，避免越积越多。
    for entry in fs::read_dir(&dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(".mealtime-")
        {
            let path = entry.path();
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
    let stamp = chrono::Local::now().format("%Y%m%d").to_string();
    let db_target = dir.join(format!("mealtime-{stamp}.db"));
    let uploads_target = dir.join(format!("mealtime-{stamp}.uploads"));
    let mut file = None;
    if !db_target.exists() {
        // 先写临时文件再改名：VACUUM 中途失败不会留下一个「同名但残缺」的
        // 快照，否则下一轮看到目标存在就直接跳过，坏快照会被永久保留。
        let tmp = dir.join(format!(".mealtime-{stamp}.db.tmp-{}", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let conn = Connection::open(db_path).map_err(|e| e.to_string())?;
        let vacuum = conn.execute("VACUUM INTO ?", [tmp.to_string_lossy().as_ref()]);
        drop(conn);
        if let Err(e) = vacuum {
            let _ = fs::remove_file(&tmp);
            return Err(format!("数据库快照失败：{e}"));
        }
        if let Err(e) = fs::rename(&tmp, &db_target) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("数据库快照落盘失败：{e}"));
        }
        file = Some(db_target);
    }
    let mut uploads_out = None;
    if uploads.is_dir() && !uploads_target.exists() {
        // 图片同理：整目录复制到临时目录，成功后再改名。半截目录不会被当成
        // 「当天已备份」，同一天的下一次检查能完整重试。
        let tmp = dir.join(format!(
            ".mealtime-{stamp}.uploads.tmp-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        if let Err(e) = copy_dir(uploads, &tmp) {
            let _ = fs::remove_dir_all(&tmp);
            return Err(format!("图片备份失败：{e}"));
        }
        if let Err(e) = fs::rename(&tmp, &uploads_target) {
            let _ = fs::remove_dir_all(&tmp);
            return Err(format!("图片备份落盘失败：{e}"));
        }
        uploads_out = Some(uploads_target);
    }
    prune(&dir)?;
    Ok((file, uploads_out))
}

fn copy_dir(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir(&path, &target)?;
        } else {
            fs::copy(&path, &target).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn prune(dir: &Path) -> Result<(), String> {
    let keep_days: i64 = std::env::var("BACKUP_KEEP_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30)
        .max(1);
    let cutoff = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64 - keep_days * 86400)
        .unwrap_or(0);
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("mealtime-") {
            continue;
        }
        let is_db = name.ends_with(".db");
        let is_uploads = name.ends_with(".uploads");
        if !is_db && !is_uploads {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if modified >= cutoff {
            continue;
        }
        let path = entry.path();
        if is_uploads {
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

/// 启动后台备份任务（BACKUP_ENABLED=false 可关）
pub fn start_backup_task(db_path: PathBuf, uploads: PathBuf) {
    if std::env::var("BACKUP_ENABLED").unwrap_or_default() == "false" {
        return;
    }
    let delay_ms: u64 = std::env::var("BACKUP_STARTUP_DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60_000);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        loop {
            let db = db_path.clone();
            let up = uploads.clone();
            match tokio::task::spawn_blocking(move || run_backup(&db, &up)).await {
                Ok(Ok((db, up))) => {
                    if db.is_some() || up.is_some() {
                        println!(
                            "[backup] 一致性快照完成：db={} uploads={}",
                            db.as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "跳过".into()),
                            up.as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "跳过".into())
                        );
                    }
                }
                Ok(Err(e)) => eprintln!("[backup] 备份失败（6 小时后重试）：{e}"),
                Err(e) => eprintln!("[backup] 备份任务异常退出（6 小时后重试）：{e}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(6 * 60 * 60)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("mealtime-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 图片复制失败（悬空软链）时：数据库快照成功、图片目标不出现、无残留临时目录；
    /// 修好源目录后同一天再跑一次能补上图片。
    #[test]
    fn backup_retries_same_day_after_uploads_failure() {
        let root = temp_root("backup");
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();
        let db_path = data.join("mealtime.db");
        init_db(&db_path).unwrap();
        let uploads = data.join("uploads");
        fs::create_dir_all(&uploads).unwrap();
        fs::write(uploads.join("ok.jpg"), b"image-bytes").unwrap();
        symlink(root.join("missing-target"), uploads.join("broken.jpg")).unwrap();

        let err = run_backup(&db_path, &uploads).unwrap_err();
        assert!(err.contains("图片备份失败"), "{err}");

        let stamp = chrono::Local::now().format("%Y%m%d").to_string();
        let backup_dir = data.join("auto-backup");
        assert!(backup_dir.join(format!("mealtime-{stamp}.db")).is_file());
        assert!(!backup_dir
            .join(format!("mealtime-{stamp}.uploads"))
            .exists());
        let leftovers: Vec<_> = fs::read_dir(&backup_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".mealtime-"))
            .collect();
        assert!(leftovers.is_empty(), "残留临时文件：{leftovers:?}");

        fs::remove_file(uploads.join("broken.jpg")).unwrap();
        let (db, up) = run_backup(&db_path, &uploads).unwrap();
        assert!(db.is_none(), "当天数据库快照已存在，不应重复生成");
        assert!(up.is_some(), "修好源目录后应补上图片镜像");
        assert!(backup_dir
            .join(format!("mealtime-{stamp}.uploads/ok.jpg"))
            .is_file());

        let _ = fs::remove_dir_all(&root);
    }
}
