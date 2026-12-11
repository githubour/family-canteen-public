use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(".")
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    println!("cargo:rerun-if-env-changed=MEALTIME_COMMIT");
    println!("cargo:rerun-if-changed=.git/HEAD");
    // 种子数据从 Node 侧 TS 源文件在构建时导出到 OUT_DIR（不进 git、不进公开仓）。
    // 私有仓里生成的是真实菜单，公开仓的 overlay 会在同一路径生成公开三菜，
    // 因此 Rust 二进制永远只带「构建时那套」种子，不会有私有菜名留在仓库里。
    println!("cargo:rerun-if-changed=../src/db/seed/dishes.ts");
    println!("cargo:rerun-if-changed=../src/db/seed/ingredients.ts");
    let out_dir = std::env::var("OUT_DIR").unwrap();
    let script = "import {SEED_INGREDIENTS} from './src/db/seed/ingredients.ts'; import {SEED_DISHES} from './src/db/seed/dishes.ts'; console.log(JSON.stringify({ingredients:SEED_INGREDIENTS,dishes:SEED_DISHES}))";
    let result = Command::new("npx")
        .args(["tsx", "-e", script])
        .current_dir("..")
        .output();
    let seed_json = match result {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if text.is_empty() {
                panic!("导出种子失败：npx tsx 退出码 0 但 stdout 为空");
            }
            text
        }
        Ok(output) => panic!(
            "导出种子失败：npx tsx 退出码 {:?}，stderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(e) => panic!("无法运行 npx tsx 导出种子：{e}（Rust 构建需要 Node 依赖）"),
    };
    std::fs::write(format!("{out_dir}/seed.json"), seed_json).expect("写 seed.json 失败");
    let commit = std::env::var("MEALTIME_COMMIT")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| git(&["rev-parse", "--short=7", "HEAD"]))
        .unwrap_or_else(|| "unknown".to_string());
    let dirty = git(&["status", "--porcelain"])
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let built = chrono_built();
    println!("cargo:rustc-env=MEALTIME_COMMIT={commit}");
    println!(
        "cargo:rustc-env=MEALTIME_DIRTY={}",
        if dirty { 1 } else { 0 }
    );
    println!("cargo:rustc-env=MEALTIME_BUILT={built}");
}

fn chrono_built() -> String {
    // 不引 chrono 到 build-deps，用系统 date 拿 ISO 时间
    Command::new("date")
        .args(["+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}
