# VIctory-NVIDIA-3070-Laptop-8GB

专为 **NVIDIA GeForce RTX 3070 Laptop 8 GB（Ampere SM86 / Windows 10 & Windows 11）** 进行实验性调优的 **VIctory** Direct3D 12 兼容层个人调试分支，当前代码快照为 **V17 FINAL（简体中文 F1 菜单）**。

> **免责声明 / Asset Policy**  
> 本仓库仅包含兼容层源代码、启动脚本与文档，**不包含任何游戏文件、二进制镜像、版权素材、NVIDIA/AMD 专有 DLL 或 Microsoft Agility SDK 文件**。所有提交文件均通过 `cargo xtask policy --staged` 静态资产策略检查。

---

## ⚠️ 重要现状说明：对照 PortWatch VI 标准，本仓库还远远没有达到可玩程度

对照社区进度追踪站 **[PortWatch VI（https://portwatch-vi.xyz/#top）](https://portwatch-vi.xyz/#top)** 的公开评估标准（`Methodology` 与 `PortWatch Lab` 社区测试规则），**本仓库目前仅处于面向单款 8 GB 笔记本显卡的早期实验与排错阶段，远远没有达到真正“可玩 / 流畅游玩（Playing well）”或“完整可玩（Complete）”的程度**，请勿将其视为成熟可玩的 PC 移植版本。具体差距如下：

| PortWatch VI 评估维度 | PortWatch VI 公开标准（`portwatch-vi.xyz/#top`） | 本仓库当前实际状态（V17 FINAL） | 结论 |
| --- | --- | --- | --- |
| **强制分辨率与帧生成禁令** | **`1440p → 4K`**（内部渲染 `2560×1440`、Quality 超分输出 `3840×2160`），**严禁任何帧生成**（DLSS FG / FSR FG / AFMF / Lossless Scaling，插帧比例 `>1%` 直接判无效） | 仅在 **Xbox Series S 配置 + 原生 1080p（`1920×1080`）** 下做过调试；高帧率脚本依赖 DLSS + `dlssg-sm86` 插帧（在 PortWatch Lab 规则下直接无效） | **未达标** |
| **帧率门槛与画面计分线** | 无帧生成 **`30 FPS`** 才算达到性能满分线（参考 RTX 4070 / R7 7700X 级平台）；**低于 `20 FPS` 时画面还原度得分按 `fps / 20` 线性打折** | 即使降到 **1080p 原生（无 DLSS/无 FG）**，轻中负载已达 `20.0–24.0 FPS`，但重负载场景（`2145`/`2346`）仍仅 `17.6–18.8 FPS`（低于 `20 FPS` 画面计分线），受限于 3070 Laptop 8 GB 物理算力 | **远未达标** |
| **画质与光追（对标 Series X）** | 对标 **Xbox Series X** 11 项清单（光照、阴影、全精度贴图、人物面部、植被、水体、天空天气、反射、**Series X 级光追光照**、载具、HUD/地图/手机）；关闭光追直接扣减画面分 | 必须强制关闭硬件光追与 BVH 构建（`VICTORY_HW_RT=0`、`VICTORY_BVH_BUILDER=0`），仅运行 Series S 规格；部分室内暗墙仍有少量残留白点与既有单帧遮挡剔除抖动 | **未达标** |
| **完整流程与长时稳定性** | `Complete (100%)` 要求：**整部游戏可完整通关至演职员表、画质与主机一致、不低于 `30 FPS`、不崩溃**；`Story progress` 占 35% 权重 | 仅在 **5 个早期剧情存档片段（95–300 秒）** 完成回归与 5 分钟耐力测试，**未验证完整主线通关与数小时连续游玩稳定性**，随时可能遇到未知崩溃、任务卡死或显存溢出 | **远未达标** |
| **独立社区验证门槛** | 上榜与计入进度条需同一光追模式下 **`>= 25` 名独立测试者**、`>= 3` 种不同 GPU 型号及足够有效样本（`perfNeff >= 6`、`renderNeff >= 5`、`memoryNeff >= 5`）与截图/帧时间日志证据 | 仅在**单台本地开发机**（i7-11700T + RTX 3070 Laptop 8 GB + Win10 19045）验证，**无多机多卡社区验证** | **未上榜 / 未验证** |

> **一句话总结**：在 PortWatch VI 的体系下，要达到 **“Playing well / Complete（`1440p → 4K`、无帧生成 `30+ FPS`、Series X 级光追画质、全程稳定通关、经独立社区多机验证）”**，本仓库无论在分辨率、原生帧率、光追完整性、主线通关覆盖还是社区验证上**都还差得很远**。本仓库仅供技术研究、调试参考与特定硬件实验使用。

---

## 实验性调优记录（V17 FINAL，核心代码 `492520ec7`）

在 V16 FINAL 基础上，经 `V17-A → B1 → B2 → B3 → B4 → B5` 六轮迭代、实机五存档基准与独立视觉质检（含严格退回并重构失败迭代 `B2`/`B4`），落地四大核心改进：

1. **根除多模型同帧闪烁与单帧消失**：
   - 移植 **`foxhound 40c316d8d`**（`PLACED_SOURCE` + 无条件 `placed_read_on_cpu` `PLACED_READER`），修补 `VICTORY_CARD_STEPS=2` 跳过在途飞行等待导致的脏上传字节问题；实测 `2145` 密集 `@every 2f` 166 帧中飞艇、中左远岛、最右远岛、右岛林下植被与丝兰 **0 次消失**（彻底消除 `B2 f2137` / `B4 f2066` 故障）。
   - 移植 **`VICTORY_ANTI_FLICKER=1`**（`dd0bd32b4` 不透明 `0xFF` 中性 Alpha、`flip_now` 遍历所有视图堆、保护更锐利纹理、整数格式与 `Shader<->Placed` `kin` 守卫，保留安全 `R8G8B8A8_UNORM` 避免深度 SRV `0x887A0001` 掉驱动），配合安全异步延迟（`VICTORY_BURY_LAG=64`、`VICTORY_LANDED_LAG=32`、`VICTORY_POOL_REST_MS=1500`）、`REPLACED` COM 引用计数守卫、`minivi #359` `watch::ahead_epoch` 与 `cool_fox #198` `AllocationBase` 分段。
2. **8 GB 长时流送防衰减（5 分钟 300 秒耐力实测通过）**：
   - 启用 `VICTORY_FILL_FREE_PIECES=1`、`VICTORY_COMPACT_SPARSE=1`、`VICTORY_DEAD_RT_FAST=1`、`VICTORY_TEXTURE_SAFE_SHOW=1`、`VICTORY_KEEP_SHOWN=2`、`VICTORY_QUEUE_SNAPSHOT=1`、`VICTORY_SPARE_WARM_MB=128`（`foxhound b890d7bf9`）与 `VICTORY_TITLE_FREE=1`，同时锁定 **`VICTORY_TEX_PARK=0`**（A/B 实测开启会推高显存至 `7,347/7,250 MiB` 触发 WDDM PCIe 换页，暴跌 `-7 FPS`）。
   - **`2346` 原生 1080p 300 秒耐力测试**：第 5 分钟尾段稳定 **`18.4–18.8 FPS`**（反而高于第 1 分钟），显存平稳 `6,831/7,250 MiB`，`FREE_BLK` 保持 **`238 MB`**，**0 崩溃 / 0 OOM / 0 `0x80070057` / 0 `past_budget`**。
3. **室内光照自然与零竞争暗墙白点去噪**：
   - 保持 `VICTORY_AMBIENT_CLEAN=0` + 真实深度 `VICTORY_AMBIENT_FLOOR=0.6` + `VICTORY_AMBIENT_FILTER=2` + `VICTORY_AMBIENT_SPECULAR_KEPT_DEPTH=1`。
   - 自研 **零跨组竞争 `8×8` LDS `r4` 暗墙去噪（`VICTORY_AMBIENT_DESPIKE=1`）**（0 额外 UAV 读取、消除 B4 的 24 次 8 帧亮度抖动，`1e-4` 暗墙下限 + `1.55x -> 1.20x` 保边限幅）：`1449` 亮度抖动归零（`max|dM|=0.99`）、室内白点降 `-16%..-24%`、`2346` 桃色卧室墙白点 **100% 清零（`0.0/0.0/0.0`）**、门洞强噪点锐减 **`91%`**。
4. **CPU 提交、着色器与超分云层修复**：
   - 移植 `mandy #3097`（`VICTORY_COMPARE_ON_SENDER=1`）、`minivi #365`（CBV 批合并 + `FillsOnly`）、`Darner 595c42ea7`（`PageEpochs::collect_after`）、`Darner 5b273e1`（插帧模式 `VICTORY_PRESENT_SENT=1`）、`minivi #363`（`VICTORY_SWEEP_ASYNC=1`）、`VICTORY_LEGACY_MUL=data`、`VICTORY_EXACT64=1`、`VICTORY_HEAP_TWIN=1`（非 ReBAR 自动守卫）、`VICTORY_WRITE_SITES=auto` 与 `minivi #332` **`VICTORY_FFX_RENDER_ALIGN=8`**（彻底修复 DLSS Performance `952×536` 体积云，独立视觉质检 `PASS`）。
   - 游戏内 **F1 简体中文设置菜单** 与 **RTX 30（SM86）全套 7 个一键启动 `.cmd` 矩阵**（含 `SafeV16` 一键回退与 `dlssg_sm86.ini` 自动复位）。

---

## 一键启动脚本说明（`scripts/rtx3070-v17/`）

脚本统一调用 [`Play-GTA6-V17.ps1`](scripts/rtx3070-v17/Play-GTA6-V17.ps1)，按需双击对应 `.cmd` 即可启动（游戏目录严格只读）：

| 启动文件 | Profile | 渲染与帧生成配置 | 8 GB 显存策略 | 适用场景 |
| --- | --- | --- | --- | --- |
| [`Play-GTA6-V17.cmd`](scripts/rtx3070-v17/Play-GTA6-V17.cmd) | `Native1080p` | Series S、原生 1080p、**DLSS 关 / 帧生成 关 / VRS 关** | `ROOM=96%` / `KeepFree=512MB` / `TEX_PARK=0` | 原生 1080p 调试与画质对照（实测 `17.6–24.0 FPS`，仍未达 30 FPS） |
| [`Play-GTA6-V17-NativeFast.cmd`](scripts/rtx3070-v17/Play-GTA6-V17-NativeFast.cmd) | `Native1080pFast` | Series S、原生 1080p、**DLSS 关 / 帧生成 关 / VRS 柔和** | `ROOM=96%` / `KeepFree=512MB` / `TEX_PARK=0` | 原生 1080p 额外约 `+0.5–0.8 FPS` |
| [`Play-GTA6-V17-QualityFG2X.cmd`](scripts/rtx3070-v17/Play-GTA6-V17-QualityFG2X.cmd) | `QualityFG2X` | Series S、**DLSS 质量（`1280×720`）+ SM86 FG 2X** | `ROOM=92%` / `FGReserve=450MB` / `PRESENT_SENT=1` | 个人测试推荐（实测约 `36–40+` 显示 FPS；不符合 PortWatch 无插帧规则） |
| [`Play-GTA6-V17-FG2X.cmd`](scripts/rtx3070-v17/Play-GTA6-V17-FG2X.cmd) | `SmoothFG2X` | Series S、**DLSS 平衡（`1096×616`）+ SM86 FG 2X** | `ROOM=92%` / `FGReserve=450MB` / `PRESENT_SENT=1` | 画质与流畅度均衡 |
| [`Play-GTA6-V17-Performance.cmd`](scripts/rtx3070-v17/Play-GTA6-V17-Performance.cmd) | `Performance` | Series S、**DLSS 性能（`952×536` 云层修复）+ SM86 FG 2X** | `ROOM=92%` / `FGReserve=450MB` / `FFX_ALIGN=8` | 最高帧率，体积云已通过独立视觉质检 |
| [`Play-GTA6-V17-FG3X.cmd`](scripts/rtx3070-v17/Play-GTA6-V17-FG3X.cmd) | `FG3X` | Series S、**DLSS 平衡（`1096×616`）+ SM86 FG 3X** | `ROOM=92%` / `FGReserve=512MB` / `PRESENT_SENT=1` | 高倍插帧模式（实测基础 `18.2–20.6`，显示 ~`55–62 FPS`，`0` 溢出） |
| [`Play-GTA6-V17-SafeV16.cmd`](scripts/rtx3070-v17/Play-GTA6-V17-SafeV16.cmd) | `SafeV16` | 一键回退至 **V16 FINAL** 独立稳定版本 | `release-v16` + `cache-v16-final` | 独立二进制与缓存一键安全回退 |

---

## 实测性能与版本对比（RTX 3070 Laptop 8 GB）

测试平台：**Intel Core i7-11700T / 32 GB RAM / NVIDIA GeForce RTX 3070 Laptop GPU 8 GB（无 ReBAR） / Windows 10 19045（Agility SDK 1.618.3）**。  
所有数据均严格遵循 **两次启动规则（Two-Launch Rule）**（L1 预热着色器缓存 -> 完全退出 -> L2 正式测试），并通过独立诊断帧 PNG 视觉审查。

### 原生 1080p（DLSS OFF / 帧生成 OFF / VRS OFF）五存档演进对比

| 版本 | Git Tag | 存档场景 | 稳态帧率（p50 / 均值 / 尾段） | 帧时间 / GPU 负载 | 峰值显存 | 稳定与视觉质检结论 |
| --- | --- | --- | --- | --- | --- | --- |
| **V14-C 基线** | `v14c-rtx3070` | `2145` / `0349` | `14.1` / `16.7` | `70.9` / `59.8 ms` (`85–87%`) | `6,168 / 6,021 MiB` | 无崩溃基准 |
| **V15-B8 FINAL2** | `v15b8-final2-zh-rtx3070` | `2145` / `0349` | `16.9` / `20.2`（`0349` 均 `20.9`） | `56.1–59.6` / `46.0–50.1 ms` | `6,603 / 6,558 MiB` | 双存档 PASS |
| **V16 FINAL** | `v16-rtx3070-release` | `0349` / `1449` / `2145` / `0648` | `20.1` / `20.3` / `17.2` / `17.1` | `46.5–55.9 ms` (`89–98%`) | `6,425–6,720 MiB` | `0` 崩溃；四存档基准对照 |
| **V17 FINAL（实验版）** | `v17-rtx3070-release` | **`0349` 码头** | **`21.5` / `21.0`（尾段 `21.3–23.4` — 历史最高）** | **`42.7–47.0 ms` / `GPU 86–97%`** | `6,417 MiB` (**`no_room=0`**) | `0` 崩溃 / `0` OOM / `0` `past_budget` / `0` 管线失败 |
| **V17 FINAL（实验版）** | `v17-rtx3070-release` | **`1449` 室内** | **`20.8` / `21.5`（尾段 `20.0–24.0`，峰值 `24.0`）** | **`41.7–50.1 ms` / `GPU 89–96%`** | `6,546 MiB` (`no_room=1`) | **PASS WITH MINOR ISSUES**（8 帧抖动 `24→0`、白点 `-16..-24%`、暗部自然 `p5=19.0`） |
| **V17 FINAL（实验版）** | `v17-rtx3070-release` | **`0648` 剧情** | **`20.0` / `20.4`（尾段 `18.1–20.1`，较 V16 `+2.1~3.0`）** | **`49.8–55.3 ms` / `GPU 84–89%`** | `6,733 MiB` (`no_room=1`) | `0` 崩溃 / `0` OOM / `0` `past_budget` / `0` 管线失败 |
| **V17 FINAL（实验版）** | `v17-rtx3070-release` | **`2145` 海滩** | **`17.8` / `21.4`（尾段 `17.2–17.8`）** | **`56.3–58.2 ms` / `GPU 83–88%`** | `6,621 MiB` (`no_room=2`) | **多模型同帧消失 `0/166` 彻底根除**（`0` 彩噪，天气 `p5=33.3` 同 V16-B `32.4`） |
| **V17 FINAL（实验版）** | `v17-rtx3070-release` | **`2346` 最新进度** | **`17.6` / `19.9`（300 秒耐力尾段 `18.4–18.8`，峰值 `21.0`）** | **`53.2–56.2 ms` / `GPU 81–90%`** | `6,831 MiB` (`FREE_BLK 238 MB`) | **桃色墙白点 `0.0/0.0/0.0` 清零**、门洞强噪点 **`-91%`**、5 分钟零衰减零崩溃 |
| **V17 FINAL `QualityFG2X`** | `v17-rtx3070-release` | **`2346` (`1280×720` + FG 2X)** | **基础 `18.1–19.4`（显示 ~`36–39 FPS`，`20/20 status 0x0`）** | `0.07 ms` 呈现前等待 | `6,568/6,800 MiB` (`past_budget=0`) | 依赖插帧，不符合 PortWatch 无插帧标准，仅供个人实验 |
| **V17 FINAL `Performance`** | `v17-rtx3070-release` | **`2145` (`952×536` + FG 2X)** | **`VICTORY_FFX_RENDER_ALIGN=8`（`14/14 status 0x0`）** | `0.07 ms` 呈现前等待 | `6,627/6,800 MiB` (`past_budget=0`) | **独立视觉质检 `PASS WITH MINOR ISSUES`（`952×536` 体积云 100% 正常）** |
| **V17 FINAL `FG3X`** | `v17-rtx3070-release` | **`0648` (`1096×616` + FG 3X)** | **基础 `18.2–20.6`（显示 ~`55–62 FPS`，`19/19 status 0x0`）** | `0.09 ms` 呈现前等待 | `6,615/6,738 MiB` (`past_budget=0`) | `0` 崩溃 / `0` `0x80070057`，退出自动复位 `dlssg_sm86.ini` `Enabled=0` |

> 完整 V9 → V16 → V17 FINAL 演进对比、逐版本 SHA-256 与回退指令请参阅 [`scripts/rtx3070-v17/VERSION-HISTORY.md`](scripts/rtx3070-v17/VERSION-HISTORY.md)。

---

## RTX 3070 Laptop 8 GB 关键实测结论（避坑指南）

1. **必须保持 `VICTORY_TEXTURE_POOL=1`、`VICTORY_TEX_PARK=0`、`VICTORY_TEXTURE_SOFT_MB=0`、`VICTORY_TEXTURE_KEEP_FREE_MB=512`、`VICTORY_SPARE_WARM_MB=128`**：A/B 实测在 8 GB 卡上开启 `VICTORY_TEX_PARK=1` 会使显存越线至 `7,347/7,250 MiB` 触发 WDDM PCIe 换页，导致 `-7 FPS` 暴跌；关闭后配合 `FILL_FREE_PIECES=1` + `COMPACT_SPARSE=1` 可稳定 5 分钟无流送衰减。
2. **必须保持 `VICTORY_AMBIENT_CLEAN=0` + `VICTORY_AMBIENT_DESPIKE=1`**：`CLEAN=1` 会导致室外强压暗部引发自动曝光泛白（`p5: 17 -> 51`）及门洞伪影；V17 的组内 `8×8` 零竞争 `DESPIKE=1` 可在保住暗部的前提下大幅抑制室内白点且零周期抖动。
3. **必须保持 `VICTORY_ANTI_FLICKER=1` + `VICTORY_BURY_LAG=64` + `VICTORY_LANDED_LAG=32` + `VICTORY_POOL_REST_MS=1500`**：在 `ASYNC_SUBMIT=1` 最高 53 列表排队下，过小的 lag/rest（如 `16/8/500ms`）会提前回收在途对象导致模型闪烁与流送枯竭。
4. **必须保持 `VICTORY_SUBMIT_DIRTY_PAGES=0`、`VICTORY_MESH_AMPLIFY=0`、`VICTORY_CARD_BUFFERS_MIN_KB=1` 与 `VICTORY_FFX_RENDER_ALIGN=8`**：兼顾零倒退与 `Performance` 档位 `952×536` 体积云正常渲染。
5. **必须遵循两次启动规则（Two-Launch Rule）**：更换新版 `victory.exe` 或新建着色器缓存后，**首次启动仅用于预热编译**，退出后**第二次启动**才能获得完整帧率与干净贴图流送。

---

## 从源码编译

```powershell
cargo build --release -p victory --bin victory
```

运行核心单元测试与策略检查：

```powershell
cargo test -p victory-gpu --lib host::card_steps::placed_wait_tests
cargo test -p victory-gpu --lib ambient::tests::the_passes_compile
cargo test -p victory-gpu --lib watch::tests -- --test-threads=1
cargo xtask policy --staged
```

### 运行时依赖

- **Windows 10 Agility SDK**：将 Microsoft `D3D12Core.dll`（`1.618.3`）放入 `victory.exe` 同级目录的 `D3D12\` 文件夹。
- **RTX 30 系 DLSS / 帧生成**：通过 `Get-NVIDIA-DLSS.cmd` 获取 Streamline/DLSS 运行库，并将 `dlssg-sm86-0.4.2`（`version.dll` + `dlssg_sm86\`）放置于 `VIctory-runtime\dlssg-sm86-0.4.2\`，`Play-GTA6-V17.ps1` 会自动按需部署与启停并在基准退出后复位 `Enabled=0`。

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

感谢社区上游与贡献者项目：[`trustno1-coder/VIctory-NVIDIA`](https://github.com/trustno1-coder/VIctory-NVIDIA)、[`TrustNo1/Darner`](https://codefloe.com/TrustNo1/Darner)、[`readmet3xt-lab/foxhound`](https://github.com/readmet3xt-lab/foxhound)、[`ProjectLeonida/mandy`](https://github.com/ProjectLeonida/mandy)、[`Androtim/MiniVI`](https://github.com/Androtim/MiniVI)、[`DoubleGhosty/cool_fox`](https://github.com/DoubleGhosty/cool_fox)、[`Zignixx/VIctory-7900XTX`](https://github.com/Zignixx/VIctory-7900XTX)、[`ReZOnGithub/VIctory-lap`](https://github.com/ReZOnGithub/VIctory-lap) 以及 [PortWatch VI](https://portwatch-vi.xyz/)。
