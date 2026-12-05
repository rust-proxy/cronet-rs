# libcronet

[English](README.md) · 简体中文

在 Rust 中使用 Chromium 的 Cronet 网络栈，通过 HTTP/2 或 HTTP/3 建立 NaiveProxy CONNECT 隧道。`NaiveClient` 负责握手和 NaiveProxy 流量填充，返回的 `NaiveConn` 可通过阻塞式 `std::io::Read` 和 `Write` 读写。项目移植自 [SagerNet/cronet-go](https://github.com/SagerNet/cronet-go)，使用其 Chromium `154.0.8037.49` 的拨号器 ABI。

Wind 和 ClashRS 已在生产环境中使用 libcronet。

| Crate | 用途 | 文档 |
| --- | --- | --- |
| [`libcronet`](https://crates.io/crates/libcronet) | 用 `NaiveClient` 建立隧道，或用 `Engine` 直接配置 Cronet | [Rust API](https://docs.rs/libcronet/0.1.0/libcronet/) |
| [`libcronet-sys`](https://crates.io/crates/libcronet-sys) | 直接调用 unsafe C 接口、定位和加载原生库 | [FFI API](https://docs.rs/libcronet-sys/0.1.0/libcronet_sys/) |

## 建立隧道

在 Linux 或 Windows 上，进入一个 Rust 可执行项目，运行以下命令。`download` 特性会在构建时下载匹配的原生库，并校验 SHA-256。

```sh
cargo add libcronet@0.1.0 --features download
```

将下例保存为 `src/main.rs`，把 `NAIVE_PROXY` 设为代理的 TLS 地址（格式为 `主机:端口`），然后运行 `cargo run`。代理要求认证时，设置 `NAIVE_USERNAME` 和 `NAIVE_PASSWORD`。代理使用私有 CA 时，将 `NAIVE_CA_FILE` 设为 PEM 证书路径。示例会建立到 `example.com:80` 的隧道，发送 HTTP 请求并打印目标服务器返回的状态行。

```rust
use libcronet::{NaiveClient, NaiveClientConfig};
use std::env;
use std::io::{BufRead, BufReader, Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: Load the verified library once, before the first Cronet call.
    unsafe { libcronet::sys::load_downloaded_library()? };

    let proxy = env::var("NAIVE_PROXY")?;
    let mut client = NaiveClient::new(NaiveClientConfig {
        server_name: Some(proxy.clone()), // Keep the port in the proxy URL.
        server_address: proxy,
        username: env::var("NAIVE_USERNAME").ok(),
        password: env::var("NAIVE_PASSWORD").ok(),
        trusted_root_certificates: env::var_os("NAIVE_CA_FILE")
            .map(std::fs::read_to_string)
            .transpose()?,
        ..Default::default()
    })?;
    client.start()?;

    {
        let mut tunnel = client.dial_and_handshake("example.com:80")?;
        tunnel.write_all(b"HEAD / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n")?;
        tunnel.flush()?;
        let mut status = String::new();
        BufReader::new(tunnel).read_line(&mut status)?;
        print!("{status}");
    }
    client.close()?;
    Ok(())
}
```

客户端默认使用 HTTP/2。如果代理支持 HTTP/3，可在 `NaiveClientConfig` 中设置 `quic_enabled: true`。

## 选择 Cronet 链接方式

Linux、Windows 和 Android 默认在运行时加载动态库，Apple 平台默认静态链接。要将经过校验的预编译静态库链接进应用，可以使用以下依赖配置：

```sh
cargo add libcronet@0.1.0 --features static-link,download-static
```

同时启用 `dynamic` 和 `static-link` 时，`dynamic` 优先。Windows 静态构建需要 MSVC，Android 静态构建需要 NDK 的目标平台链接器。iOS 和 tvOS 提供的预编译产物均为静态库。如需手动指定原生库，请参阅[原生库指南](cronet-sys/README.md)和[对应版本的预编译产物](https://github.com/rust-proxy/cronet-binaries/releases/tag/v154.0.8037.49)。
