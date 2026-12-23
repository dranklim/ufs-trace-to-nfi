# UFS Host-to-NFI 全链路 Trace 转换与仿真工具 — 完整项目规划书

- **工作目录**：`/Users/yohanz/workspace/UFS/ufs-trace-to-nfi`
- **当前状态**：`v0.2.0` 新增按 `send_time` 时间分段分析能力（`idle_gap` / `manual_ranges`、跨段全局连续 FTL 状态、主 CSV `segment_id` 列与可选分文件导出、GUI 时间轴与多段联动看板）；后续按实际 Datasheet / 大 Trace 推进 Phase 4
- **核心目标**：将 UFS 主机侧原始命令 Trace 经过 **FE → FTL → NFI** 全链路逻辑映射，生成后端实际物理地址与 NAND 操作指令序列，输出供 **RTL / 后端仿真器 / 硬件测试平台** 使用的激励文件，并同步提供 **Channel / CE / Die / Plane 负载均衡** 等统计分析与轻量可视化界面。

---

## 1. 需求基线与范围界定

### 1.1 已锁定核心决策
| 维度 | 最终决策 |
| :--- | :--- |
| **项目形态** | PC 端高性能离线转换与分析工具（核心引擎与界面解耦，同时支持 CLI 批处理与轻量 GUI） |
| **技术栈** | **Rust 核心引擎**（流式处理超大 Trace、零 GC、低内存、贴近固件位级控制习惯）+ **Tauri / 本地轻量 Web 界面** |
| **输入边界** | 从 Host 原始 Trace（CSV/TXT）起步，自主串联 `Host → FE（简化）→ FTL（简化）→ NFI（细化）` 全链路 |
| **仿真维度** | **纯逻辑映射**（不含精确时间轴与总线时序调度仿真，架构上预留未来时序扩展口） |
| **工作模式** | MVP 仅支持 **TLC 模式**，不含 SLC Cache 切换，不做 GC；纯顺序分配，仅在切换新 Block/Superblock 时生成 Erase |
| **颗粒适配** | 几何拓扑、条带顺序、指令映射与前缀全部外部 **TOML 配置化**；首个内置示例为 **YMTC X4-9070（6-Plane 16KB 3D TLC）** |
| **冷读处理** | **确定性预映射并回填 L2P**（保证真实抓包中“未写先读”的 LBA 也能稳定生成 NFI Read 激励，且重复读落到同一物理页） |
| **FTL 排布与写指令** | FTL 按 **Plane 粒度竖排**（Plane 0→5，每个 Plane 依次排 LP/MP/UP 共 48KB，单 Die 凑满 288KB）；NFI 组 Multi-plane 下发：`LP: 5×8011 + 1×801A` → `MP: 5×8011 + 1×801A` → `UP: 5×8011 + 1×8010`（暂不开 Cache Program）；切下一 `Channel/CE/Die` → 铺满当前 WL 后推进下一 WL |
| **读路径模式** | 默认全部走 **AIPR 读（异步独立 Plane 读，`0030`）**，不做 Multi-plane 读；读查 L2P 前优先命中未刷盘 Write Buffer（`wb_read_hit` 不发后端读） |
| **留空占位项** | 精确板级拓扑参数、X4-9070 Datasheet 内部 Block/WL 数、厂商专用指令前缀、下游 RTL 专有格式先用占位/默认值，后续随时补齐 |

### 1.2 明确不纳入 MVP（Phase 1–3）的范围
- 时序精确的 Channel 总线争抢、Die 忙闲状态机与 `tR / tPROG / tBERS` 延迟仿真
- SLC Cache 分区、SLC→TLC 搬移（Folding）
- 垃圾回收（GC）、磨损均衡（Wear Leveling）、坏块管理（BBT）与掉电恢复模拟

---

## 2. 真实样本 Trace 特征与解析规范

基于真实样本 `ufs-host-trace.txt`（22 列 CSV）分析，解析层需遵循以下规则：

1. **输入列结构**：
   `match, send_line_index, send_time, complete_line_index, complete_time, tag, lun, opcode, command, LBA, byte_sizes, chunksize_raw, qd_at_send, qd_at_complete, latency_ms, idle_gap_ms, uic_arg1..3, query_idn/index/selector`
2. **命令分流与过滤**：
   - **数据面/缓存控制命令（进入 FE 链路）**：
     - 读：`0x28` (`READ (10)`)、`0x88` (`READ (16)`)
     - 写：`0x2a` (`WRITE (10)`)、`0x8a` (`WRITE (16)`)
     - 释放：`0x42` (`UNMAP`)
     - 刷盘：`0x35` (`SYNCHRONIZE CACHE (10)`)、`0x91` (`SYNCHRONIZE CACHE (16)`)
   - **协议/链路管理命令（过滤并计入统计）**：
     - UIC 命令：`DME_HIBERNATE_ENTER/EXIT`、`DME_SET`、`DME_GET` 等（无 LUN/LBA）
     - Query 命令：`Read/Write Attribute`、`Set/Clear Flag` 等
3. **字段解析细节**：
   - `lun` 支持十六进制（如 `0x04`）和十进制解析。
   - 样本中 `LBA` 单位即为 `4096B`（`byte_sizes == chunksize_raw * 4096`），默认配置 `host_sector_size = 4096`，同时支持改为 `512` 以兼容其他 Trace。
   - `SYNCHRONIZE CACHE` 中 `byte_sizes = -1`、`chunksize_raw = 0`，解析器需按特殊控制命令处理，不触发 LBA 拆分。
   - 透传 `send_line_index` 与 `tag` 至 NFI 输出行，方便 RTL/平台回溯原始主机请求。

---

## 3. 系统整体架构

坚持 **核心引擎（`nfi-core`）与外壳（`nfi-cli` / `nfi-gui`）完全解耦**，全程采用**流式读写**，确保千万级行（数 GB）Trace 下内存占用可控、吞吐高效。

```mermaid
flowchart LR
    IN["Host Trace (CSV/TXT)"] --> PARSER["Streaming Parser & Filter"]
    CFG["TOML Profile (拓扑 / 条带 / 指令模板)"] -.-> FE
    CFG -.-> FTL
    CFG -.-> NFI
    PARSER --> FE["FE: 4KB 对齐拆包 + LUN 偏移 -> GLPA"]
    FE --> FTL["FTL: 紧凑 L2P / 冷读回填 / 288KB Multi-plane PU / Superblock"]
    FTL --> NFI["NFI: 物理地址编码 + 可配置 NAND 指令序列生成"]
    NFI --> EXP["Streaming Exporter (标准 CSV / 可扩展 RTL 格式)"]
    NFI --> STAT["Stats Aggregator (CH/CE/Die/Plane 负载均衡与命令统计)"]
    EXP --> GUI["轻量 GUI (Tauri / 本地 Web) & CLI"]
    STAT --> GUI
```

---

## 4. 全链路核心模块详细设计

### 4.1 前端模块（FE）
- **地址映射**：按固定 `4KB` 映射单元拆包对齐，`GLPA = lun_base_offset[lun] + lba_4k_idx`。
- **命令语义**：
  - `READ` / `WRITE`：拆分为连续的 4KB GLPA 序列下发至 FTL。
  - `UNMAP`：通知 FTL 将对应区间内的 GLPA 在 L2P 表中标记为 `INVALID`。
  - `SYNCHRONIZE CACHE`：触发 FTL 将当前 Write Buffer 中未凑满一个 PU 的待写数据强制下发（尾部不足部分按配置填充 Dummy 4KB 单元）。

### 4.2 FTL 简化模型
1. **紧凑 L2P 映射表（面向超大 Trace 内存优化）**：
   - 将物理地址压缩编码为单个 `u64`（`GPPA`），包含 `valid_bit, blk_type, ch, ce, die, plane, block, page, offset_4k(0..3)`。
   - **关键优化**：`GPPA` 内直接存线性 `page` 号，不再维护庞大的 `PageTrans Table`；进入 NFI 层时由基于规则的分段表即时换算为 `(wl_type, wl_idx, page_offset)`（详见第 4.3.1 节）。
   - 采用**按需分配的二级分页表（Page Table / Chunked Vec）**而非标准 `HashMap`，兼顾稀疏大 LBA 空间（如 LBA 跨度达数千万）与极低内存开销、无 GC 抖动。
2. **冷读处理（`deterministic_map`）**：
   - 当 `READ` 访问的 GLPA 在 L2P 中尚未映射时，通过确定性条带函数将其映射到预置数据空间的固定物理地址（`CH/CE/Die/Plane/Block/WL/Page/Offset`）并回填 L2P。
   - 保留配置项 `cold_read_policy = "deterministic_map" | "skip_unmapped"` 供按需切换。
3. **写缓冲（Write Buffer）与 PU 凑包**：
   - 读请求优先查 Write Buffer（刚写即读命中计入 `wb_read_hit_4k_units`，不发后端 NAND Read；`UNMAP` 同步失效写缓冲中对应 GLPA）。
   - 分配器直接联动 `Page2WlTable` 按当前 WL 的 `wl_type + 1` 计算 PU 大小（纯 TLC 时：单 Plane = `LP/MP/UP` 共 48KB，6-Plane 单 Die PU = `288KB`）。
4. **Superblock 与默认竖排分配器**：
   - Superblock 打通所有 `Channel × CE × Die` 上相同 Block 号。
   - **已确认分配与 NFI 组包顺序**：
     1. **FTL 侧按 Plane 粒度竖排**：Plane 0 依次排满 `LP / MP / UP`（48KB）→ Plane 1 → … → Plane 5，凑满单 Die 288KB PU；
     2. **NFI 侧组 Multi-plane TLC 写下发**：
        - `Lower Page`：`5 × 8011`（Plane 0..4）+ `1 × 801A`（Plane 5）
        - `Middle Page`：`5 × 8011`（Plane 0..4）+ `1 × 801A`（Plane 5）
        - `Upper Page`：`5 × 8011`（Plane 0..4）+ `1 × 8010`（Plane 5）
     3. 切至下一个并行单元（默认 `Channel → CE → Die`），铺满 Superblock 当前 WL 后推进 `current_page_start += wl_type + 1`；
     4. 首次打开新 Block / 换 Superblock 时，向对应 Die 生成 Multi-plane Erase（`5 × 60D1 + 1 × 60D0`）。
   - **读路径默认 AIPR 读**：每个物理 Plane 独立下发 `AIPR_READ`（`0030`），不做 MP 读（配置中保留 `read_mode` 与 `emit_read_data_out` 开关）。

### 4.3 NFI 后端与可配置颗粒模板

#### 4.3.1 基于规则的 `GPPA.PAGE` 转换（省去 PageTrans Table）
采用算法侧提供的分段规则，按不同 `blk_type` 将 Block 划分为最多 **32 个**按 `wl_type` 区分的连续区域（`wl_type` 编码：`0 = SLC`，`1 = MLC`，`2 = TLC`，`3 = QLC`，即每个 WL 的 Page 数恒为 `wl_type + 1`）：

- **每类 `blk_type` 仅需 3 个定长数组（最多 32 段，常驻 L1 Cache）**：
  - `page2wl_seg[32]`：记录各分段起始 `page` 编号（单调递增）
  - `wltype_seg[32]`：记录各分段起始 `wl` 编号
  - `wltype_list[32]`：记录各分段对应的 `wl_type`（`0..=3`）
- **给定 `(blk_type, page)` 的 O(log 32) 换算流程**：
  1. 在 `page2wl_seg[0..seg_count]` 中查找满足 `page2wl_seg[seg_idx] <= page < page2wl_seg[seg_idx + 1]` 的分段下标 `seg_idx`，记分段起始页 `page_s = page2wl_seg[seg_idx]`；
  2. `wl_type = wltype_list[seg_idx]`；
  3. `wl_idx = wltype_seg[seg_idx] + (page - page_s) / (wl_type + 1)`；
  4. `page_offset = (page - page_s) % (wl_type + 1)`（例如 TLC 下 `0=Lower, 1=Middle, 2=Upper`）。
- **配置一致性校验**：加载 TOML 时自动校验每段页数 `(page2wl_seg[i+1] - page2wl_seg[i])` 能被 `wltype_list[i] + 1` 整除，且与 `wltype_seg[i+1]` 严格自洽。MVP 纯 TLC 场景下只需 1 段（`[0] / [0] / [2]`），未来若某颗粒存在混合 WL（如首尾 SLC + 中间 TLC/QLC），无需改代码，直接增配分段即可。

#### 4.3.2 物理操作抽象与可配置指令模板
- **物理操作抽象**：每个后端操作包含完整物理坐标 `(ch, ce, die, plane, block, gppa_page, wl_type, wl_idx, page_offset, col_4k_mask)`、操作类型（`MP_PROG_MID / MP_PROG_PAGE_END / MP_PROG_LAST / SINGLE_PROG / AIPR_READ / MP_READ_MID / MP_READ_LAST / SINGLE_READ / READ_DATA_OUT / MP_ERASE_MID / MP_ERASE_LAST / SINGLE_ERASE`）及分组 ID（`mp_group_id`）。
- **指令映射模板**：由外部 TOML 文件控制，默认内置 YMTC X4-9070 示例配置（与 [ymtc_x4_9070.toml](profiles/ymtc_x4_9070.toml) 保持完全一致；精确数值、分段规则与指令前缀先留占位，后续按 Datasheet 替换）：

```toml
# profiles/ymtc_x4_9070.toml (示例占位配置，后续按实际 Datasheet 补齐)
[profile]
name = "YMTC_X4_9070_TLC_Placeholder"
description = "YMTC X4-9070 6-Plane 16KB 3D TLC 默认占位模板（AIPR读 + 8011/801A/8010 One-shot MP写）"

[trace]
host_sector_size_bytes = 4096
skip_unmatched = true
default_lun_stride_glpa = 4294967296
# 未显式配置时自动按 lun * default_lun_stride_glpa 隔离多 LUN 空间；如需覆盖可在此显式配置
[trace.lun_offsets]
# "0x00" = 0
# "0x04" = 4294967296

[nand]
channels = 2              # [占位] 后续按板卡实际 CH 数修改
ces_per_channel = 2       # [占位] 后续按板卡实际 CE 数修改
dies_per_ce = 2           # [占位] 后续按板卡实际 Die 数修改
planes_per_die = 6        # X4-9070 公开规格：6-Plane
blocks_per_plane = 1024   # [占位] 后续按 Datasheet 修改
pages_per_block = 3072    # [占位] 每个 Block 精确总 Page 数（不假设所有 WL 页数相同）
page_size_kb = 16         # X4-9070 公开规格：16KB
mapping_unit_kb = 4
default_blk_type = "tlc_default"

# 基于规则的 GPPA.PAGE -> (wl_type, wl_idx, page_offset) 分段表（唯一真相源，最多 32 段）
# 推荐写法 A：segments 按 [start_page, end_page) 显式指定哪些 page 是 SLC/MLC/TLC/QLC（支持 edge WL）
# 兼容写法 B：page2wl_seg / wltype_seg / wltype_list 固件数组（0=SLC, 1=MLC, 2=TLC, 3=QLC）
[nand.page2wl_rules.tlc_default]
blk_type_id = 0
segments = [
  { start_page = 0, end_page = 3072, wl_type = "TLC" },
]

[ftl]
mode = "tlc_only"
cold_read_policy = "deterministic_map"
read_mode = "aipr"
parallel_order = ["channel", "ce", "die"]  # 写满单 Die 288KB PU 后的切换顺序
erase_on_new_block = true
flush_pad_dummy = true
emit_read_data_out = false

[nfi.opcodes]
# 前缀默认留空，后续若特定颗粒协议需要（如 01h/02h/03h 或 09h）直接填入即可
tlc_program_prefix = { lower = "", middle = "", upper = "" }
tlc_read_prefix    = { lower = "", middle = "", upper = "" }

program_single              = "8010"
program_multiplane_mid      = "8011"
program_multiplane_page_end = "801A"
program_multiplane_last     = "8010"
read_aipr                   = "0030"
read_single                 = "0030"
read_multiplane_mid         = "0032"
read_multiplane_last        = "0030"
read_data_out               = "05E0"
erase_single                = "60D0"
erase_multiplane_mid        = "60D1"
erase_multiplane_last       = "60D0"
```

### 4.4 激励导出与统计分析
1. **默认激励导出格式（标准流式 CSV，预留 `NfiExporter` Trait 扩展自定义 RTL/平台格式）**：
   - 列定义：`seq_id, host_line, host_tag, op_type, mp_group_id, ch, ce, die, plane, block, gppa_page, wl_type, wl_idx, page_offset, sector_mask, nand_cmd, glpa_start, glpa_count, is_cold_read, is_dummy, segment_id`（`segment_id` 在关闭分段或落于手动区间外时为空；启用 `split_csv_files` 时同步生成 `<stem>_seg_000.csv` 等分片文件）
2. **分析统计指标（输出 `stats.json` + CLI 摘要 + GUI 图表）**：
   - **Host 侧统计**：总行数、各 SCSI 命令计数与数据量、过滤的 DME/Query 命令统计。
   - **负载均衡统计**：按 `Channel`、`CE`、`Die`、`Plane` 维度统计 Read / Program / Erase 次数与 4KB 数据量、占比及最大/最小负载偏斜度（Skew %）。
   - **后端效率与读特征统计**：后端读数据量分布（`4KB / 8KB / 12KB / 16KB` 计数与占比）、首读/重复读/连续读/随机读分布（Host 逻辑视角 + NFI 物理 Per-Plane 视角，单独分离 `first_touch` 避免冷启动虚高随机读）、`bus_data_out_cmds`（`05E0` 独立口径）、写放大（`WA = physical_prog_4k_units / host_write_4k_units`）、Write Buffer 读写命中/覆写/`dropped_wb_4k_units`、Dummy 填充占比、Multi-plane 写组数、消耗的 Superblock / WL 进度。

---

## 5. 工程目录规划（Rust Cargo Workspace）

项目将落地于 `/Users/yohanz/workspace/UFS/ufs-trace-to-nfi/`：

```text
/Users/yohanz/workspace/UFS/ufs-trace-to-nfi/
├── PROJECT_PLAN.md                 # 本规划书
├── Cargo.toml                      # Workspace 根配置
├── profiles/
│   └── ymtc_x4_9070.toml           # YMTC X4-9070 占位配置模板
├── crates/
│   ├── nfi-core/                   # 核心引擎库（零 UI 依赖，纯流式高性能）
│   │   └── src/
│   │       ├── config.rs           # TOML 配置结构、默认值与合法性校验
│   │       ├── parser.rs           # 流式 Trace CSV/TXT 解析与命令过滤
│   │       ├── fe.rs               # 4KB 拆包对齐 + LUN 偏移 -> GLPA
│   │       ├── ftl/
│   │       │   ├── l2p.rs          # 分页紧凑 L2P 表 + 冷读确定性预映射
│   │       │   ├── allocator.rs    # Superblock / Die 288KB Multi-plane PU 分配器
│   │       │   └── engine.rs       # FTL 调度主控（Write Buffer / SYNC / UNMAP / Erase）
│   │       ├── nfi/
│   │       │   ├── addr.rs         # GPPA 位压缩编码 + 32段规则 page->(wl_type,wl_idx,page_offset) 换算
│   │       │   └── cmd_gen.rs      # 可配置指令序列映射（8011/8010/8015 等）
│   │       ├── export/
│   │       │   ├── mod.rs          # Exporter Trait（便于后续新增 RTL 专有格式）
│   │       │   └── csv_exporter.rs # 默认流式标准 CSV 导出器
│   │       └── stats.rs            # CH/CE/Die/Plane 负载均衡与命令统计聚合
│   ├── nfi-cli/                    # 高性能命令行工具（支持大 Trace 批处理）
│   └── nfi-gui/                    # 单二进制离线 Web 看板（tiny_http + 内嵌零外网依赖 HTML/CSS/JS）
│       ├── src/main.rs             # 本地 HTTP API、后台任务进度、原生文件选择器与流式下载
│       └── assets/index.html       # 交互式配置编辑器、多维统计图表、Die×Plane热力图与命令预览表
└── samples/                        # 真实样本 Trace 与本地测试输出目录
```

---

## 6. 本机环境与工具链

- **已就绪**：`rustc 1.100.1` / `cargo 1.100.1`（`~/.cargo/bin`）、`clang++` / `g++`、`node` (`v26.12.1`) / `npm`、`python3`、`gh`（GitHub CLI）。
- **私有仓库**：`https://github.com/dranklim/ufs-trace-to-nfi`（`main` 分支，`v0.1.0` / `v0.1.1` 标签）。

---

## 7. 分阶段开发路线图与验收标准

### Phase 1 — 核心引擎 MVP（✅ 已完成并验收）
- **任务**：
  1. 初始化 Cargo Workspace 与 `profiles/ymtc_x4_9070.toml`。
  2. 实现流式 Trace 解析器，兼容样本中的 `READ(10/16)`、`WRITE(10/16)`、`UNMAP`、`SYNC` 及 `DME/Query` 过滤。
  3. 实现 FE（4KB + LUN 偏移）→ FTL（L2P + 冷读确定性回填 + 单 Die 288KB Multi-plane TLC PU 竖排 + 换 Block Erase）→ NFI 指令生成。
  4. 跑通完整样本 `ufs-host-trace.txt` 并输出标准 CSV 与终端统计摘要。
- **验收标准**：
  - 单元测试覆盖：LBA 边界对齐、L2P 读写一致性、冷读重复命中一致性、288KB PU 凑包与 SYNC 强制刷盘、Superblock 换块 Erase 触发，以及单段/多段混合（SLC/MLC/TLC/QLC）`GPPA.PAGE` 分段换算规则校验。
  - 样本 Trace 零报错转换，生成的 NFI 序列可人工核验符合 `8011/8010/8015` 及 6-Plane 排布规则。

### Phase 2 — 统计完善、配置健壮性与大文件流式优化（✅ 已完成并验收）
- **任务**：
  1. 完善 `stats.json` 导出（CH/CE/Die/Plane 负载均衡与偏斜度、命令占比、`4KB/8KB/12KB/16KB` 读数据量分布、重复读与连续/随机读分布）。
  2. 抽象 `NfiExporter` 插件口，落地流式 `CsvExporter` 与零落盘 `NullExporter`（CLI `--format stats-only`）。
  3. 完善配置校验与友好报错（64-bit GPPA 位宽上限校验、32 段 `page2wl` 整除与连续性校验、必填指令码非空校验）。
- **实测验收结果（`--release`，100 万行 61MB 合成 Trace → 140 万条 121MB NFI CSV）**：
  - **全量流式导出（`--format csv`）**：耗时 **0.86s**（约 **116 万行/秒**），**Peak RSS = 47.9 MB**（其中 L2P 紧凑分页表占 45.3 MB，写出 121MB CSV 仅增加约 278 KB 缓冲内存）。
  - **纯统计模式（`--format stats-only`）**：耗时 **0.58s**（约 **172 万行/秒**），**Peak RSS = 47.6 MB**。
  - **单元测试**：`cargo test` 13/13 全部通过，零编译警告。

### Phase 3 — 轻量图形界面（GUI）（✅ 已完成并验收，`v0.1.1` 加固）
- **任务**：
  1. 搭建单二进制离线本地 Web 看板 `crates/nfi-gui`（`nfi-gui` 自动启动 `127.0.0.1:7878` 并打开浏览器），支持 macOS 原生文件选择框直读大 Trace、拖拽上传小文件、可视化快捷编辑与完整 TOML 编辑/校验/保存、**基于字节的实时 0%–100% 进度条**与速率显示、可选 `stats.json` 落盘路径及断连容错恢复。
  2. 统计看板可视化：Channel / CE / Die / Plane 四维负载均衡堆叠柱状图、Die × Plane 负载热力图、4KB/8KB/12KB/16KB 读数据量分布图、Host vs NFI 首读/重复/连续/随机读对比图、写放大 (WA) KPI、NFI 指令分布图、可按 Op/CH/Plane/关键词筛选的分页 NFI 命令预览表，以及一键下载 `stats.json` 和流式下载 CSV。
- **`v0.1.1` 审计加固摘要**：
  - 修复混合 Block（SLC/TLC）冷读预映射页别名碰撞（升级为基于前缀和的 O(log WL) 严格双射映射）；
  - 修复超大范围 `UNMAP` 逐页遍历卡死问题（改为 chunk 粒度跳过未分配块 + 释放整块）；
  - 强化 `page2wl_rules` 上界校验（尾段对齐 `pages_per_block`）、未列示 LUN 与显式偏移避让、CSV/TSV 自动识别分隔符及 `28h` 后缀 Opcode 解析；
  - 统计口径补齐：`first_touch` 首读分离、`bus_data_out_cmds` 独立对账、`wb_write_overwrite_4k_units`、`dropped_wb_4k_units`、`write_amplification`；
  - 验收结果：`cargo clippy --workspace --all-targets -- -D warnings` 零警告，`cargo test` **16/16 全部通过**，100 万行 `--release` 全量 CSV **0.90s**（Peak RSS **48.0 MB**），纯统计 **0.60s**（Peak RSS **47.7 MB**）。

### Phase 3.5 — 时间分段分析（`v0.2.0`）
- **任务**：
  1. 解析器提取 `send_time`（支持 `s / ms / us / ns` 单位配置），支持两种切段模式：`idle_gap`（仅按数据面 `READ/WRITE/UNMAP/SYNC` 相邻间隔切段，忽略 `DME/Query`）与 `manual_ranges`（支持 `~` / `～` / `-` 与多分隔符）。
  2. **全局连续 FTL 状态**：L2P、Write Buffer 与 Superblock 跨段连续推进，仅按段独立聚合 `SimStats`、时长、IOPS 与读写带宽（MB/s）；写缓冲刷盘时保留每页真实 `segment_id` 归属。
  3. **向后兼容导出**：主 CSV 末尾追加 `segment_id` 列；可选 `SplitCsvExporter`（有界句柄 LRU ≤ 32）同步拆分 `<stem>_seg_000.csv` 等独立文件；CLI 新增 `--split-mode` / `--time-unit` / `--split-gap-ms` / `--split-ranges` / `--split-export-csv`。
  4. **GUI 联动看板**：侧边栏新增「4. 时间分段分析 (send_time)」配置卡片，看板新增时间轴分布条、分段对比表与药丸切换器（`全局总览` / `Seg N`），一键联动 KPI、负载均衡、热力图、读特征、读大小分布、命令预览筛选及分片 CSV 下载。

### Phase 3.6 — NFI 主动流控与简版忙闲窗口调度（`v0.3.0`）
- **任务**：
  1. 在 [flow_control.rs](crates/nfi-core/src/flow_control.rs) 新增可配置 `FlowControlExporter<E>`：支持全局在飞命令上限（默认 `256`，可配 `512`）与单 Die 在飞上限（默认 `18`），支持满 Die 绕过（同 Die 内严格 FIFO 保序）；不模拟读写擦冲突与硬件优先读抢占。
  2. 支持 `typical | max` 双时序角与可配置 TLC `tR`（`22 / 23 us`）、`tPROG`（`335 / 700 us`）、`tBERS`（`7000 / 16000 us`）及可选各 Channel 总线传输耗时；2 个 Channel 独立并行，同 CH 不同 Die Interleave 重叠隐藏忙碌时间。
  3. 按命令行计槽位（每条输出行占 1 槽），`tPROG / tBERS` 仅挂在组尾 `8010 / 60D0` 上，完成后整组释放；启用时 CSV 末尾追加 `issue_us,done_us,fc_wait_us` 三列（关闭时保持 21 列向后兼容）。
  4. GUI 新增「5. NFI 流控与忙闲窗口」配置卡片、「NFI 流控与忙闲窗口分析」看板（全局水位、Die 阻塞/绕过、有效并行度与隐藏时间、CH 对比条、Per-Die 明细表）以及预览表时间列；CLI 新增 `--fc-*` 系列参数。
  5. **`v0.3.1` 补充 `HOST / FTL` 命令来源区分**：换块 `Erase` 与 `Dummy` 补零写归为 `FTL`，Host 读（含冷读）与用户数据写归为 `HOST`；输出 CSV 追加 `cmd_source` 列（关闭流控 22 列 / 启用流控 25 列），并在 `stats.json`、流控统计、GUI KPI、流控对比表与预览筛选器中独立展示。
  6. **`v0.4.0` — FTL/NFI 双层流控（Per-Die 独立命令通道）**：FTL→NFI 按 Die 粒度建立独立 FIFO 通道（共 `CH × CE × Die` 个通道，默认每通道最大深度 `64` 行，满通道只反压该 Die，其他 Die 通道互不阻塞）；NFI 侧保留共享全局在飞上限（`256 / 512`）与可选单 Die 在飞上限（默认 `18`，`0` 为不限）；统计拆解 FTL 通道深度/阻塞/等待与 NFI 在飞/阻塞/等待，GUI 同步澄清 `HOST / FTL` 为同一流控池内的来源统计拆解。
  7. **`v0.4.0` 修复与优化**：
     - 超过 `MAX_PENDING_LOOKAHEAD` (2048) 时放宽 `limit` 主动推进 `now_us` 排空积压，确保 `use_send_time = false` 或同时间戳突发大 Trace 内存恒定；
     - 物理 CH 总线改为严格空闲准入（`ch_bus_free_us[ch] <= now_us` 才发，空闲时刻纳入事件推进），并对 `sum_total_busy_us = sum_array_busy_us + sum_bus_busy_us` 与 `IntervalTracker` 口径严格对齐；
     - `HOST / FTL` 来源统计将阻塞彻底拆为「通道阻塞 / NFI全局阻塞 / NFI单Die阻塞」三项精确计数；
     - `CompletionEvent` 增加确定性排序键 `(done_us, ch, die_idx, seq_id)` 并复用 `candidates_buf`；
     - GUI 将「Channel 并行条」与「Per-Die 10 列表格」改为上下全宽布局，表头改标「活跃窗口利用率」，注明「严格阻塞仅作用于 NFI 准入」，并在通道深度 / Die 上限小于单组 MP 写行数（默认 18）时在 CLI / GUI 温和告警。
  8. **记录待后续讨论/规划的优化项**：
     - `dispatch_to_die_channels` 当前使用 `blocked_dies: Vec<usize>` 线性查找 + `incoming.remove(i)` 中间搬移（Die 数很大或大突发下可能退化为 `O(N²)`），待详细讨论后再决定是否改为 `Vec<bool>` + 按 Die 分桶队列；
     - 分段级（`Seg N`）独立流控统计与 CSV/预览表拆分暴露 `ftl_ch_wait_us` / `nfi_wait_us`（当前保持 CSV 25 列稳定）。
  9. **`v0.5.0` — Partial Read、Cache Program 与非阻塞时序序列反推**：
     - **Partial Read**：默认关闭（`ftl.enable_partial_read`）；开启后单 16KB Page 内读 `4KB / 8KB` 输出独立 `PARTIAL_READ`（`read_partial` 默认 `0030`，`tR_partial = 15 / 16 us` 可配）。
     - **Cache Program**：默认关闭（`ftl.enable_cache_program`）；按 Die 暂存最近一组 `MP_PROG`，当前占位规则为「同 Die、同 Block、不同 WL」（待后续细化），命中时前组 `8010` 升级为 `8015`（`MP_PROG_CACHE`，`tCBSY = 15 / 30 us` 可配）；遇 `SYNC` / EOF / 该 Die 读或擦 / 换 Block 时以 `8010` 收尾，并精确同步重分类全局与分段 `op_counts`。
     - **观察/反推模式（默认）**：`nfi.flow_control.array_timing_blocks_issue` 默认 `false`（`tR/tR_partial/tPROG/tCBSY/tBERS` 不阻塞也不重排 NFI 下发），基于下发顺序在 GUI 绘制 Per-Die SVG 序列图/甘特图，并自动反推推荐 NFI 全局/单 Die 上限、通道深度及同 Die R/W/E 冲突建议（追加 `--fc-active-block` 或切换 GUI 下拉即可切回主动反压模式）。

### Phase 4 — 超大 Trace 压测与扩展能力预留
- **任务**：
  1. 千万级行 Trace 吞吐与内存基准测试及热点优化。
  2. 根据你后续补充的真实 X4-9070 / X5-9070 Datasheet 与 RTL 规范，替换占位配置并新增专有 Exporter。

---

## 8. 后续待补充参数清单（Placeholder Checklist）

以下项当前均已留空/设为合理占位值，不影响 Phase 1–3 开发，后续拿到对应资料时直接回填即可：

| 序号 | 待补充项 | 填入位置 | 说明 |
| :---: | :--- | :--- | :--- |
| 1 | 实际板卡 `Channel / CE / Die` 数量 | `profiles/*.toml` -> `[nand]` | 决定并行宽度与 Superblock 大小 |
| 2 | X4-9070 / X5-9070 精确 `blocks_per_plane`、`pages_per_block` | `profiles/*.toml` -> `[nand]` | 按颗粒 Datasheet 填写（支持 edge WL 混合介质） |
| 3 | 厂商专用 TLC / Multi-plane 指令前缀与 Cache Program 触发条件 | `profiles/*.toml` -> `[nfi.opcodes]` | 如 `01h/02h/03h`、`09h` 等，不需要可保持留空 |
| 4 | 各 LUN 的容量与 GLPA 偏移规划 | `profiles/*.toml` -> `[trace.lun_offsets]` | 适配多 LUN 实际分区表 |
| 5 | 下游 RTL / 仿真器 / 硬件测试平台专有激励格式 | `crates/nfi-core/src/export/` | 确定格式后实现对应 Exporter |
| 6 | 各 `blk_type` 的 `page2wl_seg / wltype_seg / wltype_list` 实际分段 | `profiles/*.toml` -> `[nand.page2wl_rules.*]` | 当前默认单段纯 TLC (`[0]/[0]/[2]`)，后续如含首尾 SLC 或混合 WL 直接填入分段数组 |
