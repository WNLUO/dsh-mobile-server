// 2026-12-18：自更新记账挪到配置解析 / 控制台初始化之前，起不来的新版本也能被回滚。
// 2026-12-12：QUIC 试点旁挂（默认关），UDP 绑定失败只告警，不影响 TCP/WSS。
// 2026-12-08：启动时解析隧道注册密钥（可选 TUNNEL_SECRET_AUTOGEN 生成并落盘）。
// 2026-12-08：控制台初始化失败改为直接退出（不再退化为放行一切的纯转发）；主控地址只认 https/回环。
//! 中转入口：安全监听默认值、可用控制面依赖与非阻塞存储初始化。
//!
//! 控制台（`PLATFORM_ENABLED=1`）是可选的：打开时它接管 `/api/platform/v1/**` 与
//! `/platform/**`，并提供隧道准入；关着的时候就是纯转发。
//!
//! 自动更新（`SELF_UPDATE=1`）也是可选的，而且**默认关**。它跟控制台无关：纯转发的
//! 机器一样能自己升级——状态记在数据目录的一个纯文本文件里，不碰数据库。
//!
//! 启动顺序里有一件事是「先绑端口、再自检」：如果上一次升级换上去的新版本需要被验证，
//! 得先把服务跑起来、自己问自己一句 `/healthz`，才谈得上「它到底行不行」。绑不上端口
//! 的版本会自己死掉，那由下一轮启动的记账兜住（见 `selfupdate`）——所以记账要排在
//! 配置解析、控制台初始化与绑端口**之前**，见下面 `note_start` 那一段。

use std::sync::Arc;
use std::time::Duration;

use dsh_relay::config::Config;
use dsh_relay::console::config::ConsoleConfig;
use dsh_relay::selfupdate::{self, Paths, Startup};
use dsh_relay::tunnel::{log, TunnelSlot};

#[tokio::main]
async fn main() {
    // `--version` 只打印版本就退出：**不读配置、不绑端口、不连隧道**。
    //
    // 自动更新要在替换文件之前「试跑一遍候选二进制」，靠的就是这条：一个起不来的
    // 包（动态链接的、架构不对的）会在这里就暴露，而不是等真换上去之后无限重启。
    // 早先这里什么参数都不认，`dsh-relay --version` 会老老实实把服务起起来——
    // 探测一下版本就多出一个监听进程，那次是人工排查时才发现的。
    if std::env::args().skip(1).any(|arg| arg == "--version" || arg == "-V") {
        println!("dsh-relay {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    // 数据目录跟着控制台的库路径走，这样老部署（`PLATFORM_DB_PATH` 指到 /opt/.../data）
    // 不用改一行配置。自动生成的隧道注册密钥也落在这里。
    let mut console_config = ConsoleConfig::from_env();
    let data_dir = std::path::PathBuf::from(&console_config.db_path)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("data"));

    // 升级状态：是不是有一个换了上去、还没验证过的新版本在等这次启动。
    //
    // **记账必须排在下面每一个 `exit(1)` 之前**：新版本起不来的最常见形态恰恰是
    // 「配置解析失败、注册密钥落不了盘、控制台初始化失败」——那些分支都在这行之后退出，
    // 记账晚一步，盘上的 attempts 就永远是 0，「同一版本连续两次没验明就换回上一版」
    // 这条判据永不成立，进程管理器只会把同一个坏文件无限拉起。data_dir 在解析 `Config`
    // 之前就能算出来，正是为了这件事；`--version` 在上面已经返回，试跑不会污染这次记账。
    let paths = Paths {
        exe: std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("dsh-relay")),
        data_dir: data_dir.clone(),
    };
    let startup = selfupdate::note_start(&paths, env!("CARGO_PKG_VERSION"));
    // 回滚判定同样排在任何初始化之前：该回滚的版本正是「这一版在这台机器上起不来」的那个，
    // 没必要先把它的配置、控制台、blob 仓库都跑一遍再换文件。
    match &startup {
        Startup::Revert { pending } => {
            selfupdate::revert(&paths, pending, "同一版本连续两次启动都没验明");
            std::process::exit(selfupdate::EXIT_RESTART);
        }
        Startup::Stranded { pending } => {
            log(format!(
                "盘上记着待验证的升级 {pending}，但这次起来的是 {}；已停止后续自动更新",
                env!("CARGO_PKG_VERSION")
            ));
        }
        Startup::Stopped { reason } => {
            log(format!("上一次自动更新失败过（{reason}），本轮不再自动升级"));
        }
        _ => {}
    }

    let mut config = match Config::from_env() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("配置错误：{message}");
            std::process::exit(1);
        }
    };
    // 注册密钥：配了就用配置，没配且开了 `TUNNEL_SECRET_AUTOGEN=1` 才生成一份落盘。
    // 默认不生成，现有部署（不校验）行为一字不变。
    match dsh_relay::config::resolve_register_secret(config.tunnel_register_secret.take(), &data_dir) {
        Ok((secret, generated)) => {
            config.tunnel_register_secret = secret;
            if let Some(generated) = generated {
                // 密钥本身不进日志：日志会被转发出去，部署方读这个文件即可。
                if generated.created {
                    log(format!(
                        "已生成隧道注册密钥并写入 {}，宿主需填同一个值（registerSecret）",
                        generated.path.display()
                    ));
                } else {
                    log(format!("已读取隧道注册密钥 {}", generated.path.display()));
                }
            }
        }
        Err(message) => {
            eprintln!("配置错误：{message}");
            std::process::exit(1);
        }
    }
    let config = Arc::new(config);

    dsh_relay::install_config(config.clone());
    if !config.host.parse::<std::net::IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(config.host == "localhost") {
        log("警告：中转正在非回环地址明文监听，请确认仅由可信TLS反向代理访问");
    }
    let slot = Arc::new(TunnelSlot::new());
    dsh_relay::install_slot(slot.clone());

    log(format!(
        "dsh-relay 启动 host={} port={} version={}",
        config.host,
        config.port,
        env!("CARGO_PKG_VERSION")
    ));

    // 控制台：默认关闭。配置不全时只打警告、不挡转发——中转的首要职责是转发，
    // 登录配置缺了不该让整台服务起不来。但 `PLATFORM_ENABLED=1` 是显式声明「这台要准入」：
    // 这时初始化失败不能退化成无准入的纯转发，那等于把所有隧道悄悄放行。直接退出，
    // 让 systemd 重启或人工介入，绝不留一个「看似在跑、实则准入全开」的进程。

    // blob 仓库必须落在绝对路径上。相对路径跟着进程 CWD 跑（systemd 下是 `/`、
    // 手动启是当时那个目录），重启一次就可能换一个地方——表现是「手机上以前推上来的
    // blob 突然全没了」，而盘上什么都没坏。这一项配错**直接起不来**：落到 `/data`
    // 或 CWD 下面再报错，损失已经造成了。
    if config.blob_store && data_dir.is_relative() {
        eprintln!(
            "配置错误：BLOB_STORE=1 要求数据目录是绝对路径，当前是 {}；\
             用 PLATFORM_DB_PATH 指一个绝对路径（例如 /opt/dsh-relay/data/console.db）",
            data_dir.display()
        );
        std::process::exit(1);
    }
    if console_config.enabled {
        // 主控回包会写本机准入（admissionMode）。明文公网地址等于把准入开关交给路径上
        // 任何中间人：回一个 200 带 open 就能锁死本地面板。这里在应用前判 scheme，
        // 不安全就只记日志、清空地址——下面的 is_slave 随即判否，不落地成被控端。
        if !console_config.master_url.is_empty()
            && !dsh_relay::config::master_url_is_secure(&console_config.master_url)
        {
            log(format!(
                "警告：主控地址 {} 不是 https 或回环，已忽略（明文公网主控可改写本机准入）",
                console_config.master_url
            ));
            console_config.master_url.clear();
        }
        for problem in console_config.problems() {
            log(format!("控制台配置问题：{problem}"));
        }
        match dsh_relay::Console::new(console_config.clone()) {
            Ok(console) => {
                // 被控端：起一个上报任务，定期把本机状态报给主控端。
                // 主控端不可达只记日志，不影响这台中转自己的转发。
                if dsh_relay::console::node::is_slave(&console_config) {
                    log(format!("被控端模式：向 {} 上报", console_config.master_url));
                    dsh_relay::console::node::spawn_reporter(
                        console_config.clone(),
                        console.store.clone(),
                    );
                }
                // 每天清一次过期会话与过期登录事务，别让它无限长。
                dsh_relay::console::node::spawn_housekeeping(console.store.clone());
                dsh_relay::install_console(console);
                log(format!(
                    "控制台已开启 api={} web={}",
                    console_config.api_prefix, console_config.web_prefix
                ));
            }
            Err(error) => {
                eprintln!("配置错误：控制台已开启但初始化失败（{error}），拒绝以无准入状态运行");
                std::process::exit(1);
            }
        }
    }

    // 历史 blob 仓库：默认关。开着时把密文落到 data 目录下，注入转发与 HTTP 两侧。
    // 建不起来（磁盘不可写等）只记日志、不挡转发——中转的首要职责仍是转发。
    if config.blob_store {
        let blob_root = data_dir.join("blobs");
        let worker_root = blob_root.clone();
        let worker_config = config.clone();
        let built = tokio::task::spawn_blocking(move || dsh_relay::blobstore::BlobStore::new(
            worker_root,
            worker_config.max_blob_bytes,
            worker_config.max_blob_per_instance_bytes,
            worker_config.max_blob_total_bytes,
            worker_config.blob_ttl_seconds,
        )).await;
        match built.unwrap_or_else(|error| Err(std::io::Error::other(error.to_string()))) {
            Ok(store) => {
                dsh_relay::install_blob_store(Arc::new(store));
                log(format!(
                    "历史 blob 仓库已开启 dir={} max_blob={}B per_instance={}B total={}B ttl={}s",
                    blob_root.display(),
                    config.max_blob_bytes,
                    config.max_blob_per_instance_bytes,
                    config.max_blob_total_bytes,
                    config.blob_ttl_seconds
                ));
            }
            Err(error) => log(format!(
                "警告：BLOB_STORE 开着但历史 blob 仓库没建起来（{}），本次启动不收 blob：{error}",
                blob_root.display()
            )),
        }
    }

    let listener = match tokio::net::TcpListener::bind((config.host.as_str(), config.port)).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("监听失败：{error}");
            std::process::exit(1);
        }
    };

    // 接受连接的循环先跑起来，后面的健康自检要真的打一个请求进来。
    {
        let slot = slot.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _peer) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(error) => {
                        log(format!("accept 失败：{error}"));
                        continue;
                    }
                };
                let slot = slot.clone();
                tokio::spawn(async move {
                    let _ = dsh_relay::serve_connection(stream, slot).await;
                });
            }
        });
    }

    // QUIC 试点：默认关，`QUIC_PILOT=1` 才在同一 UDP 端口旁挂裸 QUIC。
    // 绑不上（同端口已被 TCP 之外的进程占用、证书配错等）只打一行告警，
    // TCP 监听与 WSS 转发已经在上面跑着，绝不让试点把主链路带下去。
    match dsh_relay::quic::start(config.clone()) {
        Ok(Some(handle)) => log(format!(
            "QUIC 试点已旁挂 udp={} alpn={}",
            handle.addr,
            String::from_utf8_lossy(dsh_relay::quic::ALPN)
        )),
        Ok(None) => {}
        Err(message) => log(format!("警告：QUIC 试点未启动（{message}）；TCP/WSS 主链路不受影响")),
    }

    if matches!(startup, Startup::Verify) {
        // 换上去的新版本第一次起来。**能不能答**才叫起来了，绑上端口不算。
        let ok = selfupdate::probe_health(&config.host, config.port).await;
        if ok {
            selfupdate::confirm(&paths, env!("CARGO_PKG_VERSION"));
            log(format!(
                "自动更新到 {} 成功（/healthz 已能应答）",
                env!("CARGO_PKG_VERSION")
            ));
        } else {
            let pending = env!("CARGO_PKG_VERSION").to_string();
            selfupdate::revert(&paths, &pending, "启动后 /healthz 拿不到 200");
            std::process::exit(selfupdate::EXIT_RESTART);
        }
    }

    if config.self_update {
        // 开了自动更新却没有更新源：**拒绝启动**，不静默跳过。
        // 静默跳过会让人以为「开着」，真出事时才发现从没生效过。
        //
        // 走不到这里的情形是「官方预编译包」：那个包在编译期烤进了一组默认源
        // （见 config.rs 的 BUILT_IN_SOURCES），所以从我们发布的包装的人只要
        // SELF_UPDATE=1 就够了。自己 `cargo build` 出来的没有默认源，必须自己指定
        // ——这是刻意的：源码编的机器不该被官方二进制悄悄换掉。
        if config.self_update_sources.is_empty() {
            eprintln!(
                "错误：SELF_UPDATE=1 但没有任何更新源，也没有烤进默认源。\
                 \n  源码编译出来的版本不带默认源（避免自己编的被官方二进制替换）。要么给一个：\
                 \n    SELF_UPDATE_SOURCE=https://your-domain.example/relay-updates\
                 \n  要么改用官方预编译包（它内置了默认源）。多个源用逗号分隔，按顺序试。\
                 \n  不想用自动更新就别设 SELF_UPDATE。"
            );
            std::process::exit(1);
        }
        log(format!(
            "自动更新已开启：每 {} 小时检查一次，源 {}",
            config.self_update_interval_seconds / 3600,
            config.self_update_sources.join(" → ")
        ));
        selfupdate::spawn_self_update(selfupdate::UpdateContext {
            enabled: true,
            interval: Duration::from_secs(config.self_update_interval_seconds),
            sources: config.self_update_sources.clone(),
            paths,
        });
    }

    // 诊断：按实例统计收到的 sync 帧体积（`DEBUG_SYNC_STATS=1` 才真正开）。
    dsh_relay::mirror::spawn_sync_stats();

    // HTTP 服务已经在上面那个任务里跑了。这里只等着被信号结束。
    tokio::signal::ctrl_c().await.ok();
    log("收到退出信号".to_string());
}
