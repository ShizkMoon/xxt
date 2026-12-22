# 多阶段构建：rust 1.89 编译（Cargo.lock 中的 rusqlite 0.43 要求 rustc >= 1.89，
# 高于 Cargo.toml 声明的 rust-version 1.88），Debian slim 运行。
# 不复制 rust-toolchain.toml：它固定的是 Windows 宿主工具链，Linux 构建使用镜像自带工具链。

FROM rust:1.89-bookworm AS builder
WORKDIR /app

# 根 package 依赖 rusqlite bundled（编 C 源码）与 rustls/ring（编 C 代码），需要 C 编译器。
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential perl pkg-config ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY src ./src
RUN cargo build --release --locked --bin xxt

FROM debian:bookworm-slim

# CA 证书用于学习通 HTTPS 与 Webhook HTTPS；SQLite 为 bundled，不依赖系统 sqlite 库。
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libgcc-s1 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 xxt \
    && useradd --system --uid 10001 --gid xxt --home-dir /data --shell /usr/sbin/nologin xxt \
    && install -d -m 0700 -o xxt -g xxt /data /etc/xxt

COPY --from=builder /app/target/release/xxt /usr/local/bin/xxt

ENV XXT_HOME=/data
VOLUME ["/data"]
EXPOSE 7777
USER xxt
STOPSIGNAL SIGTERM

# 配置通过 /data/config.toml（XXT_HOME 下的默认配置路径）或 --config 挂载提供；
# 不假设镜像里存在配置文件，缺省用内置默认值启动（监听 127.0.0.1:7777）。
ENTRYPOINT ["xxt"]
CMD ["serve"]
