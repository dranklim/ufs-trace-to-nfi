# UFS Host-to-NFI 全链路 Trace 转换与分析工具

高性能 Rust 实现的 UFS 离线 Trace 转换与仿真分析工具，打通 **Host Trace → FE → FTL → NFI** 全链路逻辑映射，支持百万~千万级大 Trace 低内存流式转换、可配置颗粒/指令模板（内置 YMTC X4-9070 6-Plane 16KB 3D TLC 占位模板）、多维度负载均衡与读特征统计，以及单二进制离线 Web 可视化看板。

## 快速开始

> 如当前终端尚未将 Cargo 加入 `PATH`，先执行 `export PATH="$HOME/.cargo/bin:$PATH"`。

### 1. 启动轻量可视化界面（推荐）
```bash
cargo run --release --bin nfi-gui
```
启动后会自动打开本地浏览器看板（默认 `http://127.0.0.1:7878`）：
- 支持原生文件选择框直接流式读取本地大 Trace，也支持拖拽上传小文件；
- 支持在线修改、校验、保存 `profiles/*.toml` 颗粒与指令配置；
- 提供 Channel / CE / Die / Plane 负载均衡堆叠图、Die × Plane 热力图、4K/8K/12K/16K 读大小分布、Host vs NFI 重复/连续/随机读对比、以及可筛选的 NFI 命令流预览与一键导出；
- 支持按 `send_time` 时间分段分析（`idle_gap` 自动按空闲间隔切段 / `manual_ranges` 手动区间），提供时间轴、分段对比表与全图联动切换，并可选拆分导出 `_seg_000.csv` 等独立文件。

### 2. 命令行批处理模式（适合超大 Trace / CI）
```bash
# 全量流式导出 NFI CSV + 统计报告
cargo run --release --bin nfi-sim -- \
  --profile profiles/ymtc_x4_9070.toml \
  --input samples/ufs-host-trace.txt \
  --output samples/out_nfi_cmds.csv \
  --stats samples/out_stats.json

# 纯统计零写盘极速模式（100 万行约 0.58s，峰值内存 ~48MB）
cargo run --release --bin nfi-sim -- \
  --profile profiles/ymtc_x4_9070.toml \
  --input samples/ufs-host-trace.txt \
  --format stats-only \
  --stats samples/out_stats.json

# 按 send_time 空闲间隔自动切段（默认忽略 DME/Query），并拆分导出每段独立 CSV
cargo run --release --bin nfi-sim -- \
  --profile profiles/ymtc_x4_9070.toml \
  --input samples/ufs-host-trace.txt \
  --output samples/out_nfi_cmds.csv \
  --stats samples/out_stats.json \
  --split-mode idle-gap \
  --time-unit s \
  --split-gap-ms 100 \
  --split-export-csv

# 按手动指定时间区间分段分析（全局 FTL 状态跨段连续）
cargo run --release --bin nfi-sim -- \
  --profile profiles/ymtc_x4_9070.toml \
  --input samples/ufs-host-trace.txt \
  --output samples/out_nfi_cmds.csv \
  --split-mode manual-ranges \
  --time-unit s \
  --split-ranges "362.3~362.5, 363.7~364.0" \
  --split-export-csv

# 启用 Partial Read (4K/8K)、Cache Program (8015) 与观察/反推流控模式（tPROG/tBERS 不阻塞下发）
cargo run --release --bin nfi-sim -- \
  --profile profiles/ymtc_x4_9070.toml \
  --input samples/ufs-host-trace.txt \
  --output samples/out_fc_cmds.csv \
  --stats samples/out_fc_stats.json \
  --enable-partial-read \
  --enable-cache-program \
  --fc-enable \
  --fc-global-cap 256 \
  --fc-die-ch-depth 64 \
  --fc-die-cap 18 \
  --fc-corner typical
# 若需切回主动反压模式（tPROG/tBERS/水线阻塞下发），追加 --fc-active-block
```

### 3. 运行单元测试
```bash
cargo test
```

## 目录结构
- `profiles/ymtc_x4_9070.toml`：YMTC X4-9070 6-Plane 16KB TLC 配置模板（含 32 段 `page2wl_rules` 规则表与可配置指令码/前缀）
- `crates/nfi-core`：核心引擎库（流式解析、FE、FTL、NFI、32 段 `GPPA.PAGE` 换算、统计与导出器）
- `crates/nfi-cli`：命令行工具 `nfi-sim`
- `crates/nfi-gui`：单二进制离线 Web 看板 `nfi-gui`
- `PROJECT_PLAN.md`：完整项目规划书与待补充参数清单
