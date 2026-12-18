//! claude-all-in-one 二进制入口。
//!
//! 单二进制多角色:`--mode all` / `--mode router` / `--mode worker --instance N`;
//! 子机相关:`--mode hub`(主机上等子机来连)/ `--mode node`(子机)。
//! 见 docs/ARCHITECTURE.md §1。

mod admin;
mod egress;
mod node_modes;
mod notify;
mod registry;
mod router;
mod websearch;
mod worker;

use std::path::PathBuf;

use clap::{Parser, ValueEnum};

/// 本二进制构建自哪个 git 提交(构建时由 `GW_BUILD_COMMIT` 注入,见 Dockerfile 与
/// `scripts/build-image.sh`)。router / worker 的 `/health` 都回显它,用来核对「线上跑的
/// 就是这个提交」—— 10-23 起有三次回归都是从不受 git 管的服务器源码目录构建造成的。
/// 本地 `cargo build` 不注入时为 `unknown`。
pub const BUILD_COMMIT: &str = match option_env!("GW_BUILD_COMMIT") {
    Some(c) => c,
    None => "unknown",
};

/// 内网头:router 鉴权后把客户 key 透传给 worker,worker 据此把 usage 归属到该客户。
/// 仅在 router→worker 的 localhost 内网跳使用(对外 Authorization 不透传给 worker)。
pub const CLIENT_KEY_HEADER: &str = "x-gw-client-key";

/// Router 从原始 UA 生成的布尔标记；不透传客户端同名头或原始 UA。
pub(crate) const DESKTOP_GATEWAY_HEADER: &str = "x-gw-desktop-gateway";

/// 内网头:本次请求所属的**分组名**。worker 据此取该组的成员视图(哪些号可见 +
/// 组内优先级),不在成员集里的号对本次请求不存在。
///
/// **只由 router 依据客户 key 的分组生成**;`send_messages_to_worker` 是白名单转发,
/// 客户端自带的同名头到不了 worker,因此无法伪造/绕过分组。
/// 头缺席 = 未分组请求(worker 用全量池,与本次重构之前逐字节相同)。
pub const GROUP_HEADER: &str = "x-gw-group";

/// 请求头:下游(yapi / DOG 的 new-api)标注的**终端用户**,形如 `yapi:u123`。
///
/// 所有下游用户共用同一个 caio 客户 key,按 key 统计分不清是谁在跑批量;有了它,worker 的
/// 批量检测按 (客户 key, 终端用户) 分开计数(见 `worker::gates::user_guard`),请求日志 /
/// 用量也按它落库。由下游覆盖写(客户端自带的同名头在下游被丢弃);router 所有端点都转给
/// worker,两边都只认 [`sanitize_end_user`] 放行的值。不进上游报文。
pub const END_USER_HEADER: &str = "x-gw-end-user";
/// 终端用户标识最长多少字节。
const END_USER_MAX_LEN: usize = 64;

/// 终端用户标识清洗:只收 `[A-Za-z0-9:._-]{1,64}`,否则 `None`(当作没带)。
/// 不做裁剪 / 改写:改写过的值会和下游记的对不上。
pub fn sanitize_end_user(raw: &str) -> Option<&str> {
    let ok = !raw.is_empty()
        && raw.len() <= END_USER_MAX_LEN
        && raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'));
    ok.then_some(raw)
}

/// 从请求头取终端用户(清洗后);没带或非法 → 空串。非法值只打 debug(下游配错时可查)。
pub fn end_user_from_headers(headers: &axum::http::HeaderMap) -> String {
    let Some(raw) = headers.get(END_USER_HEADER) else {
        return String::new();
    };
    match raw.to_str().ok().and_then(sanitize_end_user) {
        Some(v) => v.to_string(),
        None => {
            tracing::debug!(len = raw.len(), "终端用户头不合规,按没带处理");
            String::new()
        }
    }
}

/// worker 明确未处理该协议入口；只由本地入口拒绝响应设置，router 不向客户透传。
pub(crate) const ENDPOINT_UNAVAILABLE_HEADER: &str = "x-gw-endpoint-unavailable";

/// 请求体超过入站上限时给客户端看的中文说明(router 与 worker 共用)。
/// `declared` 是请求头里的 Content-Length(没有就不写大小)。
pub(crate) fn payload_too_large_message(limit_bytes: usize, declared: Option<u64>) -> String {
    let mb = |bytes: f64| bytes / 1024.0 / 1024.0;
    let size = declared
        .map(|bytes| format!("约 {:.1} MB,", mb(bytes as f64)))
        .unwrap_or_default();
    format!(
        "请求体{size}超过本通道单次请求上限 {:.0} MB(通常是会话里累积了大量图片或文件)。\
         请压缩会话(如 /compact)、删掉部分图片或新开会话后重试。",
        mb(limit_bytes as f64)
    )
}

/// 优雅停机信号:SIGTERM(docker stop / systemd)或 Ctrl-C。
/// 触发后 axum 停止接收新连接,在途请求(含流式 SSE)自然跑完;不设排空上限——
/// 硬截止由 supervisor 兜底(docker 默认 10s 后 SIGKILL,systemd TimeoutStopSec)。
pub(crate) async fn shutdown_signal(role: &'static str) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::warn!("注册 SIGTERM 监听失败,仅响应 Ctrl-C: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("{role} 收到停机信号:停止接收新连接,等待在途请求完成");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    /// 单容器部署:同一进程启动 router 和指定 worker。
    All,
    /// 前置路由:鉴权 + session→worker 亲和 + 转发。
    Router,
    /// 实际反代:绑定固定出口 + 管理一组账号。
    Worker,
    /// 主机侧子机 hub:公网 TLS 口等子机来连,本地口把 worker/admin 的请求转进子机。
    Hub,
    /// 子机:主动连主机 hub,把主机的请求转给本机的 dario 管理器 / dario 进程。
    Node,
}

#[derive(Debug, Parser)]
#[command(name = "claude-all-in-one", about = "Claude All in One —— 多账号多进程反代")]
struct Args {
    /// 进程角色。
    #[arg(long, value_enum)]
    mode: Mode,

    /// worker 实例号(--mode worker 必填,对应 instances.yaml 的 instance)。
    #[arg(long)]
    instance: Option<u32>,



    /// instances.yaml 路径。
    #[arg(long, default_value = "config/instances.yaml")]
    instances: PathBuf,

    /// accounts.yaml 路径。
    #[arg(long, default_value = "config/accounts.yaml")]
    accounts: PathBuf,

    /// system.yaml 路径。
    #[arg(long, default_value = "config/system.yaml")]
    system: PathBuf,

    /// SQLite 控制面路径。
    #[arg(long, default_value = "data/control.db")]
    db: PathBuf,

    /// hub:子机连进来的公网监听地址。
    #[arg(long, default_value = "0.0.0.0:38993")]
    hub_listen: String,

    /// hub:给本机 worker/admin 用的回环监听地址。
    #[arg(long, default_value = "127.0.0.1:8790")]
    hub_local: String,

    /// hub:子机连主机用的地址(`host:port`),写进后台生成的完整令牌。
    #[arg(long)]
    public_addr: Option<String>,

    /// hub:自签证书目录(要和库一起备份:证书变了所有子机都连不上)。
    #[arg(long, default_value = "data/node-hub")]
    cert_dir: PathBuf,

    /// 子机:主机 hub 地址 `host:port`(也可用 CAIO_MASTER;完整令牌自带)。
    #[arg(long)]
    master: Option<String>,

    /// 子机:主机证书指纹(也可用 CAIO_FP;完整令牌自带)。
    #[arg(long)]
    fp: Option<String>,

    /// 子机:加入令牌(也可用 CAIO_TOKEN)。
    #[arg(long)]
    token: Option<String>,

    /// 子机:安装 ID(也可用 CAIO_INSTALL_ID)。
    #[arg(long)]
    install_id: Option<String>,

    /// 子机:本机 dario 管理器地址(也可用 CAIO_SUP_URL,默认 http://127.0.0.1:8788)。
    #[arg(long)]
    sup_url: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();

    match args.mode {
        Mode::All => {
            let instance = args.instance.unwrap_or(0);
            tracing::info!(instance, "启动单容器模式");
            tokio::try_join!(
                router::run(&args.instances, &args.db, &args.system),
                worker::run(
                    instance,
                    &args.instances,
                    &args.accounts,
                    &args.system,
                    &args.db,
                ),
            )?;
            Ok(())
        }
        Mode::Router => {
            tracing::info!("启动 router 角色");
            router::run(&args.instances, &args.db, &args.system).await
        }
        Mode::Worker => {
            let instance = args.instance.ok_or_else(|| {
                anyhow::anyhow!("--mode worker 需要 --instance N")
            })?;
            tracing::info!(instance, "启动 worker 角色");
            worker::run(
                instance,
                &args.instances,
                &args.accounts,
                &args.system,
                &args.db,
            )
            .await
        }
        Mode::Hub => {
            tracing::info!(version = %node_modes::version(), "启动子机 hub 角色");
            node_modes::run_hub(node_modes::HubArgs {
                system: &args.system,
                db: &args.db,
                listen: args.hub_listen,
                local: args.hub_local,
                public_addr: args.public_addr,
                cert_dir: args.cert_dir,
            })
            .await
        }
        Mode::Node => {
            let opts = node_modes::node_options(node_modes::NodeArgs {
                master: args.master,
                fp: args.fp,
                token: args.token,
                install_id: args.install_id,
                sup_url: args.sup_url,
            })?;
            tracing::info!(version = %opts.version, node = %opts.node_id, master = %opts.master, "启动子机角色");
            gw_node::agent::run(opts).await
        }
    }
}

#[cfg(test)]
mod end_user_tests {
    use super::*;

    #[test]
    fn sanitize_accepts_only_the_allowed_charset_and_length() {
        for ok in ["yapi:u123", "dog:42", "a", "user.name_x-1:2", &"a".repeat(64)] {
            assert_eq!(sanitize_end_user(ok), Some(ok), "应放行 {ok:?}");
        }
        for bad in ["", " yapi:1", "yapi 1", "yapi/1", "用户:1", "a\nb", "yapi:1;drop", &"a".repeat(65)] {
            assert_eq!(sanitize_end_user(bad), None, "应拒绝 {bad:?}");
        }
    }

    #[test]
    fn header_reader_returns_empty_when_missing_or_invalid() {
        let mut h = axum::http::HeaderMap::new();
        assert_eq!(end_user_from_headers(&h), "");
        h.insert(END_USER_HEADER, axum::http::HeaderValue::from_static("yapi:u123"));
        assert_eq!(end_user_from_headers(&h), "yapi:u123");
        h.insert(END_USER_HEADER, axum::http::HeaderValue::from_static("bad value"));
        assert_eq!(end_user_from_headers(&h), "");
        h.insert(END_USER_HEADER, axum::http::HeaderValue::from_bytes("用户".as_bytes()).unwrap());
        assert_eq!(end_user_from_headers(&h), "", "非 ASCII 头值当作没带");
    }
}
