# 通过 GitHub Actions 发布 wslplug

每次发布从 `main` 上的版本提交和对应的附注 tag 开始。GitHub Actions 先通过 crates.io Trusted Publishing 发布源码包，再向 GitHub Releases 上传 Windows x64 预编译包。

## 一次性配置

1. 在已存在的 `wslplug` crate 的 **Settings → Trusted Publishing** 中添加 GitHub 发布者。填写 Owner `inaku-Gyan`、Repository `wslplug`、Workflow `release.yml`，Environment 留空。 [发布工作流](../.github/workflows/release.yml)
2. 发布者配置完成后，在 GitHub 仓库的 **Settings → Secrets and variables → Actions → Variables** 中将 `WSLPLUG_AUTO_RELEASE` 设为 `true`，启用 tag 自动发布。

发布 crate 的 job 通过 OIDC 换取短期 crates.io 凭据。发布 GitHub Release 的 job 使用 Actions 提供的 `GITHUB_TOKEN`。 [crates.io Trusted Publishing](https://crates.io/docs/trusted-publishing)

## 准备版本

1. 修改 [`Cargo.toml`](../Cargo.toml) 中的 `package.version`。在 Windows 上运行 `cargo check`，更新 [`Cargo.lock`](../Cargo.lock) 中的 `wslplug` 版本。提交这两个文件和本次发布的改动。
2. 检查 README 中的运行要求和用法。准备面向用户的发布说明，写清可见变化和需要执行的升级步骤。发布说明写在附注 tag 的正文中。
3. 将版本提交推送或合并到 `main`，确认该提交通过 CI，并在两个发布渠道确认本次使用新版本号。可在 Windows 上用 `cargo publish --dry-run --locked` 预先检查打包后的 crate。 [CI 工作流](../.github/workflows/ci.yml)

## 推送 tag

在干净的工作区同步 `main` 后，对选定的版本提交执行以下命令。以 `v0.2.0` 为例，按实际版本替换命令中的 tag，并把说明写入 Git 打开的编辑器。

```powershell
git switch main
git pull --ff-only
git status --short
git tag -a v0.2.0
git push origin refs/tags/v0.2.0
```

tag 必须与 `Cargo.toml` 完全对应。预发布使用 `version = "0.2.0-rc.1"` 与 `v0.2.0-rc.1`。保留已推送的 tag 指向的提交。

## 检查发布结果

在 Actions 中查看该 tag 的 Release 工作流。它会校验版本、附注 tag 和 `main` 提交历史，复用 `windows-2025` 上的格式检查、Clippy、单测和锁定依赖的优化构建，然后验证 crate 打包以及 `wslplug.exe --help` 输出的版本。CI 和发版使用仓库固定的 Rust 版本。 [Rust 工具链](../rust-toolchain.toml)

- 在 [crates.io](https://crates.io/crates/wslplug) 核对版本和 README。稳定版本可以在 Windows 上通过 `cargo install wslplug --locked --version 0.2.0` 验证安装。
- 在 [GitHub Releases](https://github.com/inaku-Gyan/wslplug/releases) 核对发布说明、`wslplug-x86_64-pc-windows-msvc.zip` 和 `SHA256SUMS`。ZIP 中应包含 `wslplug.exe`、`README.md` 和 `LICENSE`。下载后用 `Get-FileHash wslplug-x86_64-pc-windows-msvc.zip -Algorithm SHA256` 核对校验值，再运行解压后的 `wslplug.exe --help`。
- 确认正式版本标为 **Latest**，候选版本标为 **Pre-release**。如果补发较旧的正式版本，按需要在 GitHub 上把较新的正式版本重新设为 **Latest**。

## 恢复失败的发布

| 情况 | 处理方式 |
| --- | --- |
| 检查、构建或 OIDC 认证遇到临时故障 | 查看失败 job 的日志，修复 runner、网络或 Trusted Publisher 配置后，选择 **Re-run failed jobs**。 |
| `cargo publish` 报错或等待索引更新超时 | 先查 crates.io 上的目标版本。若已上传，等索引更新后重跑失败 job。工作流会在索引校验值与重新打包的 crate 匹配后继续发布 GitHub Release。若上传失败，排查错误后重跑失败 job。 |
| crate 已发布，GitHub Release 失败 | 仅重跑 `publish-github`。它会复用本次运行中校验过的 ZIP，补齐草稿里的附件后再发布。Actions 产物保留 30 天。 |
| 已发布的内容和 tag 构建结果不匹配，或需要修正源码或工作流 | 核对两个渠道的发布状态。在 `main` 提交修正，准备新版本和新 tag。 |

重跑使用原 tag 和提交。 [重跑 GitHub Actions job](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/re-run-workflows-and-jobs) · [Cargo 发布行为](https://doc.rust-lang.org/cargo/commands/cargo-publish.html#description)
