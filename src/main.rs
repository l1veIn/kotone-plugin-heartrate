//! `kotone-plugin-heartrate.exe`：基于 MCP 2025-11-25 的双通道心率感应插件。

use kotone_plugin_heartrate::bridge;
use kotone_plugin_heartrate::engine::HeartRateEngine;
use kotone_plugin_heartrate::model::PluginConfig;

const HELP: &str = "kotone-plugin-heartrate：心率感应插件（MCP 2025-11-25）。
由 MCP 宿主（如 Kotone）经标准输入输出启动。
支持 Windows 原生低功耗蓝牙心率带（GATT 0x180D / 0x2A37）与本机 HTTP（127.0.0.1:17830）双通道心率采集。";

#[tokio::main]
async fn main() {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("--version" | "-V") => {
            println!("{} {}", bridge::NAME, bridge::VERSION);
            return;
        }
        Some("--help" | "-h") => {
            println!("{HELP}");
            return;
        }
        Some(other) => {
            eprintln!("不认识的参数：{other}\n\n{HELP}");
            std::process::exit(2);
        }
        None => {}
    }

    let engine = HeartRateEngine::new(PluginConfig::default());
    if let Err(err) = bridge::serve_stdio(engine).await {
        eprintln!("MCP 服务运行失败：{err}");
        std::process::exit(1);
    }
}
