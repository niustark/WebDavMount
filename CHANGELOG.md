# 更新日志（CHANGELOG）

本项目所有显著改动记录于此。
格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循语义化版本。

## [0.1.9] - 2027-01-02

### 修复

- **挂载失败 0xD0000035（WinFsp 装重了）**：电脑上同时残留老式 `WinFsp` 服务与 2.2 的 SxS 驱动时，两者争抢 `\Device\WinFsp.Disk`，老式驱动启动报 183，挂载直接失败。现在程序启动时自动检测并删除已停止的老式服务（权限不足时弹一次管理员确认），随后自动改用 SxS 驱动，**无需重启电脑、也无需重装 WinFsp**。
- 若自动清理未成功（例如管理员确认被取消），挂载失败的提示改为给出「以管理员身份运行重试 → 卸载后只装 2.2」两条路径，不再只说「先重启电脑」。

### 变更

- 挂载失败日志的环境摘要新增 `形态=` 一行（`SxS` / `普通` / `混合` / `无驱动`），方便远程判断 WinFsp 安装形态。
- 自动清理只针对处于停止状态的老式服务；老式驱动正在运行时不动它。

### 验证

- 真机复现：开发机建老式 `WinFsp` 服务 → 启动新版程序 → 老式服务被自动删除、SxS 驱动保持运行、同进程 V:/Y: 挂载成功（0 ms 就绪）。
- 单元测试 3/3 通过。

## [0.1.8] - 2027-01-01

### 修复

- **挂载失败 0xD000000E**：WinFsp 内核驱动未加载（服务 ImagePath 指向已删除的缓存路径）。修复方式：将 `winfsp-x64.sys` 复制到 `C:\Program Files (x86)\WinFsp\` 非 SxS 路径并设为 AUTO_START。
- **挂载失败 0xD0000008**：DLL 从 SxS 路径加载时设备名会带后缀，与普通驱动不匹配。修复方式：`preload_system_winfsp` 优先从非 SxS 路径加载 DLL。

### 变更

- **传输层迁移：reqwest → ureq 2.12.1**（`dav.rs`、`update.rs`），删除 reqwest 依赖：
  - 流式 PUT 前显式设置 `Content-Length`，避免 ureq 默认走 chunked 编码；
  - 自写 TLS 连接器（rustls + AcceptAny + PEM 客户端证书），自签名证书放行但仍校验签名；
  - Digest 认证 401 挑战循环保留；系统代理对齐环境变量与注册表；
  - 非 2xx 响应错误统一映射回 `io::Error`。
- **编译档位调整**（`Cargo.toml`）：release 改为 `opt-level="z"` + `panic="abort"`；通过 `[profile.release.package]` 将 ureq / rustls / quick-xml 三个传输热路径依赖单独拉回 opt-level 3，保吞吐不缩体积。

### 重构

- **main.rs 瘦身**：1674 行 → 489 行。
- **新增诊断模块 `src/winfsp_diag.rs`**（438 行）：承接注册表读取、WinFsp 版本校验、DLL 预载、错误码解释等全部诊断逻辑。
- **UI 模块拆分**：新增 `src/ui/{mod, theme, widgets, editor, view, about}.rs`，App 结构体留根，主题 / 控件 / 编辑器 / 列表 / 关于各归其位。
- **代码去冗余**：
  - FNV 哈希 4 份实现合并为 `util::fnv1a`；
  - 时间戳函数 2 份合并为 `util::now_secs`；
  - 大小格式化函数统一为 `util::human_bytes`（<1KB 显示整数 B，其余 1 位小数，最大至 TB）；
  - `cache.rs` 双 LRU 共用一套 `oldest_first`（按修改时间稳定排序）；
  - 删除死代码 SampleWindow；`active_count` 改为零克隆实现；vendor 的 `build.rs` 4 个警告清零；
  - `preload_system_winfsp` 复用 `reg_string`，注册表读取函数参数化。

### 性能

- 可执行文件体积：6.49 MB → **4.60 MB**（-29%）。
- 常驻内存：195 MB → **179 MB**。

### 验证

- 单元测试 3/3 通过。
- 真机全流程验证：V:/Y: 挂载（首次探测 0ms）、列目录、GET 读文件、20 MB 流式 PUT 上传 + 内容校验一致、DELETE 正常。
- 新版实机无故障运行 20+ 分钟后正常退出。
- 已知遗留：服务端 401 PROPFIND 刷新失败为旧有问题，与本次迁移无关。

## [0.1.7] 及更早版本

未在此文件记录。线上发布信息见 `version.json` 与发布说明。
