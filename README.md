# VIctory-NVIDIA-3070-Laptop-8GB

专为 **NVIDIA GeForce RTX 3070 Laptop 8 GB（Ampere SM86 / Windows 10 & Windows 11）** 进行实验性调优的 **VIctory** Direct3D 12 兼容层个人调试分支，当前代码快照为 **V19 FINAL（实机三存档 LLVM PGO + 简体中文 F1 菜单）**。

> **免责声明 / Asset Policy**  
> 本仓库仅包含兼容层源代码、启动脚本与文档，**不包含任何游戏文件、二进制镜像、版权素材、NVIDIA/AMD 专有 DLL 或 Microsoft Agility SDK 文件**。所有提交文件均通过 `cargo xtask policy --staged` 静态资产策略检查。

---

## ⚠️ 重要现状说明：对照 PortWatch VI 标准，本仓库仍未达到主机级完整可玩标准

对照社区进度追踪站 **[PortWatch VI（https://portwatch-vi.xyz/#top）](https://portwatch-vi.xyz/#top)** 的公开评估标准（`Methodology` 与 `PortWatch Lab` 社区测试规则），**本仓库目前仍处于面向单款 8 GB 笔记本显卡（35W TDP CPU）的实验与排错阶段，尚未达到 “Playing well / Complete” 标准**，请勿将其视为成熟可玩的 PC 移植版本。具体进展与差距如下：

| PortWatch VI 评估维度 | PortWatch VI 公开标准（`portwatch-vi.xyz/#top`） | 本仓库当前实际状态（V19 FINAL） | 结论 |
| --- | --- | --- | --- |
| **强制分辨率与帧生成禁令** | **`1440p → 4K`**（内部渲染 `2560×1440`、Quality 超分输出 `3840×2160`），**严禁任何帧生成**（DLSS FG / FSR FG / AFMF / Lossless Scaling，插帧比例 `>1%` 直接判无效） | 在 **Xbox Series S 配置 + 原生 1080p（`1920×1080`）** 下调优；高帧率脚本依赖 DLSS + `dlssg-sm86` 插帧（在 PortWatch Lab 规则下不计入原生分） | **未达标** |
| **帧率门槛与画面计分线** | 无帧生成 **`30 FPS`** 才算达到性能满分线（参考 RTX 4070 / R7 7700X 级平台）；低于 `20 FPS` 时画面还原度得分按 `fps / 20` 线性打折 | **1080p 原生（无 DLSS/无 FG/无 VRS）**在 `0450` 300s 稳态已达 **`26.1 p50 / 27.9 max FPS`**（`38.4 ms`），`0349`/`1449` 达 `21.5–22.9 FPS`，但重负载场景（`2145` `7,271 draws`）仍为 `18.6–19.0 FPS`，受限于 3070 Laptop 8 GB 与 35W CPU 物理瓶颈，仍未稳过原生 30 FPS | **接近但未达标** |
| **画质与光追（对标 Series X）** | 对标 **Xbox Series X** 11 项清单（含 **Series X 级硬件光追光照**）；关闭光追直接扣减画面分 | 8 GB 显存下关闭硬件光追与 BVH 构建（`VICTORY_HW_RT=0`、`VICTORY_BVH_BUILDER=0`），使用 clean-room Series S/X `NoRt` 表 + 零跳着色器策略（已拒绝破坏 GI 的 ray-binning 跳过），5 存档独立视觉 QA 均通过，室内外光照接近零售水准 | **无硬件光追** |
| **完整流程与长时稳定性** | `Complete (100%)` 要求：整部游戏可完整通关至演职员表、不低于 `30 FPS`、不崩溃 | 已通过 **7 个剧情存档二次启动回归** 与 **`0450` 300 秒（5 分钟）耐力测试（0 崩溃 / 0 OOM / 0 衰减）**，但尚未覆盖完整主线通关与数小时连续游玩 | **仅覆盖早期剧情** |
| **独立社区验证门槛** | 需同一光追模式下 **`>= 25` 名独立测试者**、`>= 3` 种不同 GPU 型号与公开证据 | 仅在**单台本地开发机**（i7-11700T 35W + RTX 3070 Laptop 8 GB + Win10 19045）实测验证 | **单机自测** |

---

## V18 → V19 FINAL 核心工程进展（核心代码 `39c3ff0ee`，三存档实机 LLVM PGO）

在 **V18 FINAL（`3cb5248e2`）** 基础上，历经 **`V19-A → V19-A2 → V19-B → V19-B2 → V19-C (PGO) → V19-D / V19 FINAL (PGO)`** 六轮迭代、严格二次启动对照与独立 5 存档视觉质检，落地四大核心突破：

1. **根治 Low 帧卡顿、贴图错位与“越玩越卡”衰减（`V19-A / V19-A2`）**：
   - 将线性扫描 `RetirementQueue` 重构为 `O(1)` 分桶 `BTreeMap`（彻底消除 `13.6 ms` bury 锁停顿），配合批量 `release_dynamic_batch` 与 `88%/93%` 8 GB 显存池修剪、lazy depth twins 与 `VICTORY_CARD_CPU_FILE=1`（`CARD_LAZY_STAGING=0`）。
   - 锁定 **`VICTORY_KEEP_SHOWN=checked`**（根除 `1206` 夜间室内错误图集/贴图错位）、`VICTORY_AMBIENT_FLOOR=0.6,0.25,8.0`、`NAN_SCRUB` 与 `OPT_INTERP_LIVE`。
2. **彻底修复 Windows 10 待机缓存引发的命令分配器抖动（`V19-B / V19-B2`）**：
   - 移植 `AddressHash` `FastMap`、读锁优先 `shadow::loose_in + MAKING`、`StateHold`、`VICTORY_DYNAMIC_CHUNK=256`、`VICTORY_PRELUDE_SHARED=1`、`VICTORY_KEEP_HOST_BUFFERS=1`、`VICTORY_FORWARD_PLACED=1`、`PooledBarriers` 及 `VICTORY_EXIT_AFTER_WORLD_S` PGO 退出钩子。
   - 定位并修复 Windows 10 物理可用内存跌破 3 GiB 时 `residency::pressured()` 永久锁死导致 **每秒新建/销毁 415 个 D3D12 命令分配器** 且静默关闭 `KEEP_HOST_BUFFERS` 的严重问题：改用 `critical_commit()` 门控后分配器波动降至 **`0.0 made / 0.0 let go`**，`PREP` 直降 **`-3.8 ms`**；同时 A/B 实测证明 Ampere 必须保持 **`VICTORY_PARTS_ONE_CALL=0`**（避免全局 `SYNC_ALL` 屏障清空 L2 带来的 `+2.05 ms` GPU 倒退）。
3. **零画质损失着色器、提交等待与 Write-Watch 加速（`V19-C / V19-D`）**：
   - 移植 `MiniVI e8ed1c064`（将 `Quiet` 严格限定于 carded 缓冲并传递 GPU 变更字节，避免非 carded 同步遗漏）与 `2150e8ab5` 1024 项 2 路组相联 TLS `MirrorCache`。
   - 移植 **`Darner 229c01475`** 带 lane proof 的同半波 LDS 批处理（`lds_batch.rs`，`VICTORY_LDS_BATCH=1`，保留原组屏障与缓存指纹）、**`Darner 12285298f / 3c8469ce6`** 依赖作用域堆与纹理上传提交等待、**`Hybrid 33560aa02`** 无分配 `PageEpochs::any_matching` 遍历与 **`Lap a7ee2d9b9`** 1/16 采样计时；同温控同负载（`~4,500 draws/帧`）下比 `V19-C PGO` 实测再快 **`+1.00 FPS / -1.9 ms`**（GPU `-1.15 ms`），`host.rs` 精简至 `871 KiB`。
4. **实机 3D 三存档 LLVM PGO 构建与诚实视觉把关（`V19 FINAL`）**：
   - 在 `0450`（白天户外）、`2145`（海滩水体植被）、`1449`（室内高 draw 厨房）采集 `~36 MB` 实时 3D 剖面数据，使用 `rustc 1.98.1` 同源 `llvm-profdata` 合并并以 ThinLTO + `codegen-units=1` 编译最终 `release-v19\victory.exe`（`19.44 MB`，`.rdata D3D12SDKVersion=618`）。
   - **独立 5 存档视觉 QA（`V19D-diag` 173–212 帧/档）**：`V19 FINAL`（`UAV_FOLD=1`、`LDS_BATCH=1`、零额外着色器跳过）**5/5 全部通过**（`0450`/`1449`/`2346`/`2145` PASS，`1206` 稳态与 V19-A2 像素级一致）；同时实测 **`cb6adcc6da2613ff,66d8f8f6a74feddb`（`RayBinning`）跳过** 会导致全场景 GI 暗部死黑塌陷（`2145` 青墙亮度降 `-60%`），已**坚决剔除**。

---

## 一键启动脚本说明（`scripts/rtx3070-v19/`，同步保存至 `A:\GTA TOOL\`）

脚本统一调用 [`Play-GTA6-V19.ps1`](scripts/rtx3070-v19/Play-GTA6-V19.ps1)，双击对应 `.cmd` 即可启动（游戏目录严格只读，所有缓存/存档/日志均保存在 `A:\GTA TOOL\VIctory-runtime\`）：

| 启动文件 | Profile | 渲染与帧生成配置 | 8 GB 显存策略 | 适用场景 |
| --- | --- | --- | --- | --- |
| [`Play-GTA6-V19.cmd`](scripts/rtx3070-v19/Play-GTA6-V19.cmd) | `Native1080p` | Series S、原生 1080p、**DLSS 关 / 帧生成 关 / VRS 关** | `ROOM=92%` / `KeepFree=512MB` / `KEEP_SHOWN=checked` | **默认推荐（最高画质）**：零超分零插帧，`0450` 300s 稳态 `26.1 p50 / 27.9 max FPS` |
| [`Play-GTA6-V19-NativeFast.cmd`](scripts/rtx3070-v19/Play-GTA6-V19-NativeFast.cmd) | `Native1080pFast` | Series S、原生 1080p、**DLSS 关 / 帧生成 关 / VRS 柔和** | `ROOM=92%` / `KeepFree=512MB` / `TEX_PARK=0` | 原生 1080p 额外小幅提速 |
| [`Play-GTA6-V19-QualityFG2X.cmd`](scripts/rtx3070-v19/Play-GTA6-V19-QualityFG2X.cmd) | `QualityFG2X` | Series S、**DLSS 质量（`1280×720`）+ SM86 FG 2X** | `ROOM=92%` / `FGReserve=450MB` / `PRESENT_SENT=1` | 高流畅剧情游玩（实测 `22/22 FG status 0x0`，约 `44–56+` 显示 FPS） |
| [`Play-GTA6-V19-FG2X.cmd`](scripts/rtx3070-v19/Play-GTA6-V19-FG2X.cmd) | `SmoothFG2X` | Series S、**DLSS 平衡（`1096×616`）+ SM86 FG 2X** | `ROOM=92%` / `FGReserve=450MB` / `PRESENT_SENT=1` | 画质与流畅度均衡 |
| [`Play-GTA6-V19-Performance.cmd`](scripts/rtx3070-v19/Play-GTA6-V19-Performance.cmd) | `Performance` | Series S、**DLSS 性能（`952×536` 云层修复）+ SM86 FG 2X** | `ROOM=92%` / `FGReserve=450MB` / `FFX_ALIGN=8` | 最高帧率档位 |
| [`Play-GTA6-V19-FG3X.cmd`](scripts/rtx3070-v19/Play-GTA6-V19-FG3X.cmd) | `FG3X` | Series S、**DLSS 平衡（`1096×616`）+ SM86 FG 3X** | `ROOM=92%` / `FGReserve=512MB` / `PRESENT_SENT=1` | 高倍插帧模式 |
| [`Play-GTA6-V19-SafeV18.cmd`](scripts/rtx3070-v19/Play-GTA6-V19-SafeV18.cmd) | `SafeV18` | 一键回退至 **V18 FINAL** 独立稳定版本 | `release-v18` + `cache-v18-final` | 独立二进制与缓存一键安全回退 |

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

> 完整 V9 → V18 → V19 FINAL 演进对比、逐版本 SHA-256 与回退指令请参阅 [`scripts/rtx3070-v19/VERSION-HISTORY.md`](scripts/rtx3070-v19/VERSION-HISTORY.md)。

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
- **RTX 30 系 DLSS / 帧生成**：通过 `Get-NVIDIA-DLSS.cmd` 获取 Streamline/DLSS 运行库，并将 `dlssg-sm86-0.4.2`（`version.dll` + `dlssg_sm86\`）放置于 `VIctory-runtime\dlssg-sm86-0.4.2\`，`Play-GTA6-V19.ps1` 会自动按需部署并在退出后复位 `Enabled=0`。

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
