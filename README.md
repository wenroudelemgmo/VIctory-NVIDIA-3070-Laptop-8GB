# VIctory-NVIDIA-3070-Laptop-8GB

专为 **NVIDIA GeForce RTX 3070 Laptop 8 GB（Ampere SM86 / Windows 10 & Windows 11）** 进行实验性调优的 **VIctory** Direct3D 12 兼容层个人调试分支，当前代码快照为 **V20.1 FINAL（实机四存档 LLVM PGO + 贴图闪烁/白模/错误图集根治 + 简体中文 F1 菜单）**。

> **免责声明 / Asset Policy**  
> 本仓库仅包含兼容层源代码、启动脚本与文档，**不包含任何游戏文件、二进制镜像、版权素材、NVIDIA/AMD 专有 DLL 或 Microsoft Agility SDK 文件**。所有提交文件均通过 `cargo xtask policy --staged` 静态资产策略检查。

---

## ⚠️ 重要现状说明：对照 PortWatch VI 标准，本仓库仍未达到主机级完整可玩标准

对照社区进度追踪站 **[PortWatch VI（https://portwatch-vi.xyz/#top）](https://portwatch-vi.xyz/#top)** 的公开评估标准（`Methodology` 与 `PortWatch Lab` 社区测试规则），**本仓库目前仍处于面向单款 8 GB 笔记本显卡（35W TDP CPU）的实验与排错阶段，尚未达到 “Playing well / Complete” 标准**，请勿将其视为成熟可玩的 PC 移植版本。具体进展与差距如下：

| PortWatch VI 评估维度 | PortWatch VI 公开标准（`portwatch-vi.xyz/#top`） | 本仓库当前实际状态（V20 FINAL） | 结论 |
| --- | --- | --- | --- |
| **强制分辨率与帧生成禁令** | **`1440p → 4K`**（内部渲染 `2560×1440`、Quality 超分输出 `3840×2160`），**严禁任何帧生成**（DLSS FG / FSR FG / AFMF / Lossless Scaling，插帧比例 `>1%` 直接判无效） | 在 **Xbox Series S 配置 + 原生 1080p（`1920×1080`）** 下调优；高帧率脚本依赖 DLSS + `dlssg-sm86` 插帧（在 PortWatch Lab 规则下不计入原生分） | **未达标** |
| **帧率门槛与画面计分线** | 无帧生成 **`30 FPS`** 才算达到性能满分线（参考 RTX 4070 / R7 7700X 级平台）；低于 `20 FPS` 时画面还原度得分按 `fps / 20` 线性打折 | **1080p 原生（无 DLSS/无 FG/无 VRS）**在 `0228` 实测达 **`25.1–26.7 FPS`**（305s 长测稳态 `22.2 p50 / 24.1 max`）、`2056` 达 **`25.2 p50 / 26.6 max`**、`0450` 达 **`24.0 p50`**、`1449` 达 **`21.9–23.9 FPS`**、显存压低至 **`4.66–4.98 GiB`**（较 V19 省 ~`1.6 GiB`），但最重海滩（`2145` `7,377 draws`）仍为 `18.4–19.6 FPS`，受限于 3070 Laptop 8 GB 与 35W CPU 物理瓶颈，仍未稳过原生 30 FPS | **接近但未达标** |
| **画质与光追（对标 Series X）** | 对标 **Xbox Series X** 11 项清单（含 **Series X 级硬件光追光照**）；关闭光追直接扣减画面分 | 8 GB 显存下关闭硬件光追与 BVH 构建（`VICTORY_HW_RT=0`、`VICTORY_BVH_BUILDER=0`），使用 `SHADER_OPT=8191` + `NEUTRAL_ALPHA=0`（根除毛发/胡须/植被白卡闪烁）+ 零跳着色器策略，**6 存档独立最终视觉 QA 全部通过（148 张 PNG，0 P0）** | **无硬件光追** |
| **完整流程与长时稳定性** | `Complete (100%)` 要求：整部游戏可完整通关至演职员表、不低于 `30 FPS`、不崩溃 | 已通过 **9 个剧情存档二次启动回归（`2,593` 条管线 0 失败）** 与 **`0228` 305 秒（5+ 分钟）耐力测试（显存 `+10 MiB` 平坦曲线、0 崩溃 / 0 OOM / 0 衰减）**，但尚未覆盖完整主线通关与数小时连续游玩 | **仅覆盖早期剧情** |
| **独立社区验证门槛** | 需同一光追模式下 **`>= 25` 名独立测试者**、`>= 3` 种不同 GPU 型号与公开证据 | 仅在**单台本地开发机**（i7-11700T 35W + RTX 3070 Laptop 8 GB + Win10 19045）实测验证 | **单机自测** |

---

## V19 → V20.1 FINAL 核心工程进展（核心代码 `6d71146fc`，四存档实机 LLVM PGO）

在 **V19 FINAL（`39c3ff0ee`）** 基础上，历经 **`V20-A2 → V20-B → V20-C → V20-D..D6 → V20.1`** 多轮迭代、全部补丁先代码审计（含只读 Codex 深度审计）再经 **1,356 项 RTX 3070 D3D12 硬件单测** 与多存档独立视觉 QA 验证，落地五大核心升级：

1. **贴图队列饥饿治理与 8 GB 显存直降 ~1.6 GiB（`V20-A2`，`7a5180173`）**：
   - 修复全部 10 项硬件 D3D12 单元测试，根治长时游玩贴图队列饥饿（`fresh_cursor`、放宽角色贴图 `baking` 与 `catchup_active`、`VICTORY_TEXSPK_PASS_MS=24`、`VICTORY_HEAP_TEXTURES_PIECE_MS=12`、`VICTORY_POOL_SMALL=auto + APART=1`、`OCCLUSION_FAR=1`、`COMING_WAITS=1`）。全 9 存档稳态显存从 V19 的 `6.3–6.45 GiB` 降至 **`4.66–4.98 GiB`**（`block_growth_refusals=0`、`no_room=0`、`first_refused=0`）。
2. **GPU 着色器编译器大升级与毛发/植被白卡根治（`V20-B`，`faa054908`）**：
   - 移植 `SimplifyCFG` + 守卫合并、`InstCombine` + known-bits + 浮点 Select/PHI 网、原生 FP16 链、`VICTORY_MOVREL_WATERFALL=1`、`slot_word`/CBV `mark_pure`、宽平坦加载、Typed/Structured SRV CSE 与 `Effect::Lanes` SIMT 正确性守卫（`VICTORY_SHADER_OPT=8191`）；搭配 `standin_component_mapping` 与 **`VICTORY_NEUTRAL_ALPHA=0`** 彻底消除 `1206` 发际线/胡须与户外植被的 1 帧白卡闪烁。
3. **CPU 提交瓶颈削减、Shape 泄漏根治与异步 DSP 音频池（`V20-C`，`bbc3cdfe2`）**：
   - 统一 `canonicalize_placed_words` 规范化 placed-view Shape（消除 `VIEWS.shapes` 16.7 倍泄漏与读写锁争用，并在硬件测试中拦截修复了 `Spills::decode` 切片越界）；以精确名称 `NameGate` 替代 64 分段 PSO 锁；跳过无等待 GPU join 排空使 `ExecuteCommandLists/帧` 在 `2145` 上直降 **`-55%`（`73.6 → 33.1`）**、`0228` 降 **`-30%`（`42.4 → 29.9`）**，并将 `late_most` 提至 `512`（`0.0 settles/帧`）；加入描述符元数据内存影子、无锁 `RESTING` 位图、作用域 `copy_barrier()` 与 2 线程异步 DSP 卷积池（保留 `ramp()` 平滑增益与 Gate 2 P1 防重叠等待）。
4. **四存档实机 LLVM PGO 构建与 6 存档独立视觉 QA（`V20 FINAL`）**：
   - 采集 `0228 / 0450 / 2145 / 1449` 共 4 份独立真机 3D `.profraw`（`~48.4 MB`），合并并以 ThinLTO + CGU=1 编译 `release-v20\victory.exe`（`.rdata D3D12SDKVersion=618`）；**`Play-GTA6-V20.cmd` 实测 `0228` 原生 1080p 达 `25.2–26.7 FPS`**，305s 长测显存 `4,711 → 4,721 MiB` 零衰减，**6 存档（`0228/0450/1449/2346/1206/2145`）独立视觉 QA（148 张 PNG）全部通过（0 P0）**。
5. **零额外显存贴图保活互锁、错误图集与人物白模根治（`V20-D..D6 → V20.1`，`3c9a02e6c` → `6d71146fc`）**：
   - 经只读 Codex 源码审计定位并彻底修复长时贴图闪烁/不加载、跨槽位错误图集与人物偶发白模：引入 `RetentionState`（`SeqCst` Dekker 互锁）+ RAII `RetentionLease`/`WriteTicket` 防止 `Kin::Moved` 在常规队列等待时被 VA 原地复写；全 4 处绑定点改用精确 `SlotBinding`（`as_raw()` 校验）；在 `tail_hash` 外增补非尾部 `mip_sample` 校验（单轮多拦截 **`4,206+`** 例同尾异 mip 错配）；补齐 `through_copy` 映射空洞拷贝与直传 GPU-detile `Arc<CpuStaging>` 固定；新增 `FLAG_MOVED` 快翻通道、`Told::Defer` + 16 帧租约防死锁看门狗，并将紧急队列配额调优为 `SOON_MAX=16 / MOVED_MAX=8` 防止冷启动新贴图饥饿。
   - 实机 **1,356/1,356** RTX 3070 硬件单测通过；多存档独立视觉 QA 中 `same_bytes others` 直降 **16–20 倍（`6.43% → 0.32%–0.38%`）**，全存档 **`0` 帧错误图集**、**`0` 帧中途回退**、`2346`/`1449`/`1255` **`0` 帧人物白模**、`2346` 地板/门洞冷启动黑块归零（`~117f → 0f`），左墙冷启动缩短 ~48%，队列延迟迅速收敛至 **`0.8` 帧**。

---

## 一键启动脚本说明（`scripts/rtx3070-v20/`，同步保存至 `A:\GTA TOOL\`）

脚本统一调用 [`Play-GTA6-V20.ps1`](scripts/rtx3070-v20/Play-GTA6-V20.ps1)，双击对应 `.cmd` 即可启动（游戏目录严格只读，所有缓存/存档/日志均保存在 `A:\GTA TOOL\VIctory-runtime\`）：

| 启动文件 | Profile | 渲染与帧生成配置 | 8 GB 显存与核心策略 | 适用场景 |
| --- | --- | --- | --- | --- |
| [`Play-GTA6-V20.cmd`](scripts/rtx3070-v20/Play-GTA6-V20.cmd) | `Native1080p` | Series S、原生 1080p、**DLSS 关 / 帧生成 关 / VRS 关** | `SHADER_OPT=8191` / `NEUTRAL_ALPHA=0` / `DSP_ASYNC=2t` / `KEEP_SHOWN=checked` | **默认推荐（主机级原生画质）**：`0228` 实测 `25.1–26.7 FPS`，VRAM `~4.7 GiB` |
| [`Play-GTA6-V20-NativeFast.cmd`](scripts/rtx3070-v20/Play-GTA6-V20-NativeFast.cmd) | `Native1080pFast` | Series S、原生 1080p、**DLSS 关 / 帧生成 关 / VRS 柔和** | `ROOM=92%` / `KeepFree=512MB` / `TEX_PARK=0` | 原生 1080p 额外小幅提速 |
| [`Play-GTA6-V20-QualityFG2X.cmd`](scripts/rtx3070-v20/Play-GTA6-V20-QualityFG2X.cmd) | `QualityFG2X` | Series S、**DLSS 质量（`1280×720`）+ SM86 FG 2X** | `ROOM=92%` / `FGReserve=450MB` / `PRESENT_SENT=1` | 高流畅剧情游玩（实测 `24/24 FG status 0x0`，约 `46–56+` 显示 FPS，退出自动复位 `Enabled=0`） |
| [`Play-GTA6-V20-FG2X.cmd`](scripts/rtx3070-v20/Play-GTA6-V20-FG2X.cmd) | `SmoothFG2X` | Series S、**DLSS 平衡（`1096×616`）+ SM86 FG 2X** | `ROOM=92%` / `FGReserve=450MB` / `PRESENT_SENT=1` | 画质与流畅度均衡 |
| [`Play-GTA6-V20-Performance.cmd`](scripts/rtx3070-v20/Play-GTA6-V20-Performance.cmd) | `Performance` | Series S、**DLSS 性能（`952×536` 云层修复）+ SM86 FG 2X** | `ROOM=92%` / `FGReserve=450MB` / `FFX_ALIGN=8` | 最高帧率档位 |
| [`Play-GTA6-V20-FG3X.cmd`](scripts/rtx3070-v20/Play-GTA6-V20-FG3X.cmd) | `FG3X` | Series S、**DLSS 平衡（`1096×616`）+ SM86 FG 3X** | `ROOM=92%` / `FGReserve=512MB` / `PRESENT_SENT=1` | 高倍插帧模式 |

---

## 实测性能与版本对比（RTX 3070 Laptop 8 GB）

测试平台：**Intel Core i7-11700T (35W) / 32 GB RAM / NVIDIA GeForce RTX 3070 Laptop GPU 8 GB（无 ReBAR） / Windows 10 19045（Agility SDK 1.618.3）**。  
所有数据均严格遵循 **两次启动规则（Two-Launch Rule）**，且全部通过 `0 OOM / 0 崩溃 / 0 管线失败` 校验。

### 原生 1080p（DLSS OFF / 帧生成 OFF / VRS OFF）版本演进与 7 存档实测

| 版本 | Git Tag | 存档场景 | 稳态帧率（p50 / 均值 / 峰值） | 帧时间 / PREP / CB | 峰值显存（预算 `7,250 MiB`） | 稳定与视觉质检结论 |
| --- | --- | --- | --- | --- | --- | --- |
| **V14-C 基线** | `v14c-rtx3070` | `2145` / `0349` | `14.1` / `16.7` | `70.9` / `59.8 ms` | `6,168 / 6,021 MiB` | 无崩溃基准 |
| **V16 FINAL** | `v16-rtx3070-release` | `0349` / `1449` / `2145` / `0648` | `20.1` / `20.3` / `17.2` / `17.1` | `46.5–55.9 ms` | `6,425–6,720 MiB` | 四存档基线 |
| **V17 FINAL** | `v17-rtx3070-release` | `0349` / `1449` / `0648` / `2145` / `2346` | `21.5` / `20.8` / `20.0` / `17.8` / `17.6` | `42.7–58.8 ms` | `6,417–6,831 MiB` | 五存档稳定，`2346` 300s 零衰减 |
| **V18 FINAL** | `v18-rtx3070-release` | `0450` / `1449` / `1206` / `0349` / `2145` | `22.9` / `23.3` / `22.8` / `21.9` / `19.1` | `42.9–52.4` / `PREP 28–38` / `CB 7.4–13.0` | `6,229–6,650 MiB` | Series S/X `NoRt` 表 + `SKIPRT=0` 四档 QA PASS |
| **V19 FINAL（`Play-GTA6-V19`）** | `v19-rtx3070-release` | **`0450` 最新剧情（105s / 300s 耐力）** | **`25.2` 启动器实测 / 300s 稳态 `26.1 p50 / 25.9 均 / 27.9 峰`** | **`38.4–39.7 ms` / `PREP 24.3–25.4` / `CB 3.8–4.5`** | **`6,368→6,387 MiB`（峰 `6,464`，`FREE_BLK 266 MB`）** | **5/5 视觉 QA PASS**，300s 尾段快于开局，**`0.0` 分配器/秒**，彻底无“越玩越卡” |
| **V19 FINAL（7 档矩阵）** | `v19-rtx3070-release` | **`0349` 码头** | **`21.95 p50`（峰 `22.90`）** | `45.5` / `29.9` / `5.9` | `6,256 MiB` | `0` 崩溃 / `0` OOM / `0` 越界 / `~1 GiB` 显存余量 |
| **V19 FINAL（7 档矩阵）** | `v19-rtx3070-release` | **`1449` 室内厨房** | **`21.50 p50`（峰 `21.80`）** | `46.5` / `31.1` / `5.3` | `6,313 MiB` | **视觉 QA PASS**（与 V19-A2 亮度差 `<1.1 L`，无频闪） |
| **V19 FINAL（7 档矩阵）** | `v19-rtx3070-release` | **`0648` / `1206` / `2346` / `2145`** | **`19.90` / `19.70` / `19.35`（峰 `20.9`） / `18.60`（`7,271 draws`）** | `50.3–53.8` / `CB 6.0–7.0`（较 V18 减半） | `6,320–6,453 MiB` | **`2346`/`2145` PASS，`1206` 根治错误图集**，`0` 崩溃 / `0` OOM |
| **V19 FINAL `QualityFG2X`** | `v19-rtx3070-release` | **`0450`（`1280×720` + SM86 FG 2X）** | **基础 `21.9`（`4,448 draws`，显示 ~`44–50+ FPS`）** | `0.65 ms` DLSS / `0.08 ms` 呈现前等待 | `FGReserve=450` / **`past_budget=0`** | **`22/22 FG status 0x0`**，`555` 次 DLSS `0` 失败，退出自动复位 `Enabled=0` |
| **V20 FINAL（`Play-GTA6-V20`）** | `v20-rtx3070-release` | **`0228` 最新沙龙（冒烟 / 305s 耐力）** | **`26.7` 冒烟（`25.1 p50 / 26.1 max`）/ 305s 热机 `22.2 p50 / 24.1 max`** | **`37.4–39.8 ms` / `PREP 22.6–23.9` / `CB 4.3`** | **`4,663–4,847 MiB`（较 V19 省 `1.65 GiB`，`FREE_BLK 227 MB`）** | **6/6 独立视觉 QA 全部通过**，`0228` 零缺陷 PASS，305s 显存仅漂移 `+10 MiB`，`0.0` 分配器/秒 |
| **V20 FINAL（9 档矩阵）** | `v20-rtx3070-release` | **`2056` / `0450` / `1449` / `0349`** | **`24.6–25.2` / `24.0` / `21.9`（`V20-C` `23.9`）/ `20.8–22.1`** | `39.6–48.0 ms` / `ExecuteCommandLists` **`-30%~-55%`** | **`4,540–4,978 MiB`**（较 V19 省 `1.35–1.65 GiB`） | `0450`/`1449` 独立 QA 通过，**`0` 崩溃 / `0` OOM / `0` `no_room` / `0` 管线失败** |
| **V20 FINAL（9 档矩阵）** | `v20-rtx3070-release` | **`0648` / `1206` / `2346` / `2145`** | **`20.1` / `19.3` / `18.0`（峰 `19.6`） / `18.4`（`V20-C` `19.3 p50 / 21.3 max`）** | `49.9–55.6 ms` / `PREP 34.9` (`-1.2 ms` PGO) | **`4,793–4,968 MiB`**（较 V19 省 `1.43–1.65 GiB`） | **`1206` 根除发际线/胡须白卡闪烁**，`2346`/`2145` 稳态零缺陷 PASS |
| **V20 FINAL `QualityFG2X`** | `v20-rtx3070-release` | **`0228`（`1280×720` + SM86 FG 2X）** | **基础 `22.8`（`3,384 draws`，显示 ~`46–48 FPS`）** | `0.74 ms` DLSS / `0.07 ms` 呈现前等待 | `FGReserve=450` / **`past_budget=0`** | **`24/24 FG status 0x0`**，`213` 次 DLSS `0` 失败，`0.0` 分配器/秒，自动复位 `Enabled=0` |
| **V20.1 FINAL（`Play-GTA6-V20`，贴图闪烁/白模/错图集根治）** | `v20.1-rtx3070-release` | **`0228` 沙龙 / `1255` Lucia / `2346` 卧室 QA** | **`25.2`（`0228`） / `19.3 p50`（峰 `19.9`，`5,902 dr`，`1255`）** | **`39.6 ms`（`PREP 23.9 / CB 4.2`） / `50.2–51.9 ms`** | **`4,669–4,888 MiB`**（峰 `4,870–5,096`） | **`1,356/1,356` 硬件单测 + 独立 QA PASS**：`same_bytes others` **`0.32%–0.38%`**（较 D5 降 **16–20 倍**），**`0` 帧错误图集 / `0` 帧人物白模 / `0` 帧地板门洞黑块**，`0` 崩溃 / `0` OOM / `0` 管线失败 |

> 完整 V9 → V19 → V20 FINAL 演进对比、逐版本 SHA-256 与回退指令请参阅 [`scripts/rtx3070-v20/VERSION-HISTORY.md`](scripts/rtx3070-v20/VERSION-HISTORY.md)。

---

## RTX 3070 Laptop 8 GB 关键实测结论（避坑指南）

1. **必须保持 `VICTORY_PARTS_ONE_CALL=0`**：在 RTX 3070 Laptop 上开启合并全局 `SYNC_ALL/ACCESS_COMMON` 增强屏障会清空 Ampere L2 缓存，导致 **`+2.05 ms` GPU 倒退**。
2. **绝不可跳过 `cb6adcc6da2613ff,66d8f8f6a74feddb`（`RayBinning`）或开启 `VICTORY_RT_SKIP_*=1`**：实测虽可降 `2.1 ms` GPU，但会导致全场景间接光暗部死黑塌陷与人物头发泛灰。
3. **必须保持 `VICTORY_KEEP_SHOWN=checked`、`VICTORY_TEXTURE_POOL=1`、`VICTORY_TEX_PARK=0`、`VICTORY_CARD_CPU_FILE=1`、`VICTORY_CARD_LAZY_STAGING=0`、`VICTORY_PORT_L0=0`、`VICTORY_PORT_CONSTANTS=0`**：兼顾零错误图集、8 GB 显存 5 分钟零衰减与 Windows 10 19045 NVIDIA 驱动零死锁。
4. **必须遵循两次启动规则（Two-Launch Rule）**：全新编译或清理缓存后，**首次启动仅用于预热编译**，退出后**第二次启动**才能获得完整帧率与干净画面。

---

## 从源码编译（支持实机 LLVM PGO）

```powershell
# 普通原生优化构建
cargo build --profile release-native -p victory --bin victory

# 核心单元测试与资产策略检查
cargo test -p victory-shader --lib -- lds_batch
cargo test -p victory-gpu --lib -- watch:: host::keep:: host::parts:: host::segments:: host::check_cut shadow::card_staging_tests host::aside:: texture::hoist::
cargo xtask policy --staged
```

### 运行时依赖

- **Windows 10 Agility SDK**：将 Microsoft `D3D12Core.dll`（`1.618.3`）放入 `victory.exe` 同级目录的 `D3D12\` 文件夹。
- **RTX 30 系 DLSS / 帧生成**：通过 `Get-NVIDIA-DLSS.cmd` 获取 Streamline/DLSS 运行库，并将 `dlssg-sm86-0.4.2`（`version.dll` + `dlssg_sm86\`）放置于 `VIctory-runtime\dlssg-sm86-0.4.2\`，`Play-GTA6-V20.ps1` 会自动按需部署并在退出后复位 `Enabled=0`。

---

## 游戏内常用快捷键

| 按键 | 功能 |
| --- | --- |
| **`F1`** | 打开 / 关闭 **简体中文设置菜单**（支持键盘方向键、手柄与鼠标操作） |
| **`F2`** | 开启 / 关闭性能瓶颈实时提示（Advisor） |
| **`F3`** | 开启 / 关闭实时性能监控面板 |
| **`F8`** | 切换载具视角自动回正 |
| **`F9`** | 手动切换鼠标锁定 |
| **`[` / `]`** | 降低 / 提高鼠标灵敏度（步进 15%） |

---

## 致谢与上游项目

感谢社区上游与贡献者项目：[`trustno1-coder/VIctory-NVIDIA`](https://github.com/trustno1-coder/VIctory-NVIDIA)、[`TrustNo1/Darner`](https://codefloe.com/TrustNo1/Darner)、[`readmet3xt-lab/foxhound`](https://github.com/readmet3xt-lab/foxhound)、[`ProjectLeonida/mandy`](https://github.com/ProjectLeonida/mandy)、[`Androtim/MiniVI`](https://github.com/Androtim/MiniVI)、[`DoubleGhosty/cool_fox`](https://github.com/DoubleGhosty/cool_fox)、[`Zignixx/VIctory-7900XTX`](https://github.com/Zignixx/VIctory-7900XTX)、[`ReZOnGithub/VIctory-lap`](https://github.com/ReZOnGithub/VIctory-lap)、[`Bebrik229/VIctory-NVIDIA-Hybrid`](https://github.com/Bebrik229/VIctory-NVIDIA-Hybrid) 以及 [PortWatch VI](https://portwatch-vi.xyz/)。
