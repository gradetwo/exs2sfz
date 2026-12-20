# exs2sfz

**简体中文** | [English](README.md)

把 **Logic Pro 的 EXS24 / Sampler 音色（`.exs`）转成 SFZ**，同时把采样批量转成 **FLAC**。

针对 [convertWithMoss](https://github.com/git-moss/convertWithMoss) 的几个痛点重写：

| 问题 | convertWithMoss | 本项目 |
| --- | --- | --- |
| 速度 | 用户实测一晚上只转出 300–400 MB | libFLAC 后端下 **14 个音色 / 169 MB 用 4.8 秒**（4 核 x86 实测，M2 Max 会更快） |
| 新格式 | 旧版本遇到 `Unknown EXS block type: 7/8/10/11` 直接报错 | 按块长度安全跳过，未知块不影响结果 |
| 批量 | 需要 GUI 逐个点 | 传一个目录递归找 `.exs`，自动定位采样，并行转换 |
| 同键位多组 | 无特殊处理，播放时叠加 | 自动 `seq_length`/`seq_position` 轮循 |
| 采样目录 | 依赖 macOS 绝对路径 | 多根目录索引 + 六级匹配（含 type 11 书签）+ Unicode 归一化 |
| 高级参数 | 大多只映射区域与循环 | 包络/滤波/弯音/复音/组级偏移都写进 `<global>`/`<group>` |
| 卡住时 | 只能看着不动 | 超过 15 秒没进展就打印「哪个音色、卡在哪一步」，并区分是在等内存、等磁盘还是在算（见 11.2） |

---

## 1. macOS（M 系列）上使用

```bash
# 1) 装 libFLAC —— 这是速度关键，见第 5 节
brew install flac

# 2) 构建
cargo build --release          # 产物 target/release/exs2sfz

# 3) 确认后端
./target/release/exs2sfz --backends x
# libflac  : 可用（最快）
# cli      : 可用（/opt/homebrew/bin/flac）
# builtin  : 始终可用（纯 Rust 兜底）
# 当前选用 : libflac
```

macOS 专属处理：

| 项 | 做法 |
| --- | --- |
| libFLAC 加载 | `dlopen` 依次尝试 `libFLAC.14/12.dylib`、`/opt/homebrew/lib/`、`/usr/local/lib/`，不写死路径、也不需要 `DYLD_LIBRARY_PATH` |
| 线程 QoS | 启动时把工作线程提到 `QOS_CLASS_USER_INITIATED`。默认 QoS 下系统会把后台线程丢到能效核并降频，实测吞吐差 20% 以上 |
| 文件名 Unicode | macOS 返回 NFD（`e` + 组合重音），EXS 里常是 NFC。索引和查找都做 NFC 归一化，否则带重音的采样名永远匹配不上 |
| 文件系统大小写 | 统一小写比较，APFS 默认的大小写不敏感行为和源库一致 |
| 线程数 | 默认取 `available_parallelism()`（M2 Max = 12），性能核 + 能效核一起上，总吞吐最高 |
| Logic 12 资源库 | 自动把 `~/Music/Logic Pro Library.bundle` 等标准位置加入采样根目录（见 7.5） |

> Apple Silicon 上 ALAC **没有**专用解码硬件（那是给 H.264/HEVC 视频的），解码走 CPU + NEON。
> 因此本项目没有引入 AudioToolbox/CoreAudio FFI：自研的 ALAC 并行解码实测已达 **1350× 实时**（719 秒音频 0.53 秒解完），
> 在总耗时里占比不到 15%，换系统 API 的收益撑不起跨平台维护成本。真正值得加速的是**编码**，见第 5 节。

## 2. 构建

```bash
cargo build --release
cargo test --release           # 端到端测试（合成 EXS -> SFZ + FLAC，含 macOS NFD 名字用例）
```

运行期唯一的外部依赖是可选的 `flac`（用于 libflac / cli 后端）。不装也能跑，会自动退到内置纯 Rust 编码器。

## 3. 用法

```bash
# 单个音色
./target/release/exs2sfz "/path/Sampler/Drums & Percussion/Conga Bright Performance.exs" -o sfz_out

# 批量：给一个目录，递归找 .exs，自动找对应采样
./target/release/exs2sfz "/Music/Logic/Sampler" --sample-root "/Music/Logic" -o sfz_out

# 批量（不指定采样根目录）：自动从 .exs 向上 3 级 + Logic 标准库位置推断
./target/release/exs2sfz "/Music/Logic" -o sfz_out

# Logic Pro 12：整个资源库就是一个 bundle，直接指过去即可
./target/release/exs2sfz "$HOME/Music/Logic Pro Library.bundle" -o sfz_out --skip-existing

# 中断后重跑，已完成的自动跳过
./target/release/exs2sfz "/Music/Logic" -o sfz_out --skip-existing

# 先看看解析出来的结构（zone/group/采样/区间），不写文件
./target/release/exs2sfz --inspect "/path/xxx.exs"

# 看完再解码一遍每个 FLAC 校验帧数
./target/release/exs2sfz "/path/xxx.exs" --verify
```

真实库的目录关系（`tree.txt` 那种，`.exs` 和采样分处两棵子树）：

```
Logic/
├── Sampler Instruments/Drums & Percussion/Conga Bright Performance.exs
└── Samples/Drums & Percussion/Percussion/Conga Bright_consolidated.caf
```

传 `Logic/` 直接跑即可：`.exs` 会被递归找到，`Samples/` 会被自动索引，EXS 里记录的
`/Library/Application Support/.../Conga Bright_consolidated.caf` 靠文件名匹配到实际位置。

输出结构（一个音色一个目录，重名自动加 `_2`、`_3`）：

```
sfz_out/
└── Conga_Bright_Performance/
    ├── Conga_Bright_Performance.sfz
    ├── .exs2sfz_source            # 记录源 .exs，重跑时复用同一目录
    └── samples/
        ├── 0001_tb_basstone_k57_1-6.flac
        └── ...
```

### 参数

| 参数 | 说明 |
| --- | --- |
| `-o, --out <DIR>` | 输出根目录，默认 `sfz_out` |
| `--sample-root <DIR>` | 采样搜索根目录，可重复。默认取输入目录 + `.exs` 向上 3 级祖先 + Logic 标准位置（含 `Logic Pro Library.bundle`） |
| `--backend auto\|libflac\|cli\|builtin` | FLAC 编码后端，默认 `auto`（挑最快的） |
| `--backends` | 列出各后端可用性后退出 |
| `--format flac\|wav\|copy` | `flac` 默认；`wav` 输出 PCM；`copy` 直接复制原文件，SFZ 用 `offset`/`end` 定位 |
| `--flac-effort fast\|normal\|best` | 压缩力度（映射到 libFLAC 的 0 / 5 / 8） |
| `-j, --jobs <N>` | 线程数，默认 = 可用核数 |
| `--flat` | 采样与 SFZ 放同一层（默认 `samples/` 子目录） |
| `--verify` | 写完后重新解码校验帧数 |
| `--cache-mb <MB>` | 已解码音频缓存上限，默认 2048 |
| `--mem-mb <MB>` | **同时解码**的音频内存预算，默认按物理内存 1/3 自动取（2048–16384）。超过预算的单个大文件会独占跑，其余排队而不是把机器打进 swap（见 11.2） |
| `--stall-warn <SEC>` | 多久没有任何进展就打印「当前卡在哪一步」，默认 15；`0` 关闭（见 11.2） |
| `--instrument-timeout <SEC>` | 单个音色超过这么多秒就放弃它、继续下一个，默认 `0`（不限制）。跑整晚时建议给个 600（见 11.2） |
| `--no-round-robin` | 关闭轮循，同键位多组改为叠加 |
| `--no-choke` | 不输出 `group`/`off_by` 排他组（与 convertWithMoss 对齐时用） |
| `--no-instrument-params` | 不把包络/滤波器/力度跟踪写进 `<global>`（播放器不支持这些 opcode 时用） |
| `--skip-existing` | 跳过已转换过的音色（断点续跑） |
| `--report <FILE>` | 输出 JSON 报告（含缺失采样、耗时、体积、匹配方式统计） |
| `--polyphony <N>` | 覆盖 `<global> polyphony`（默认取 EXS 的复音数，单音连奏时为 1） |
| `--inspect` / `--dry-run` / `-q` | 结构打印 / 空跑 / 安静模式 |

## 4. 性能实测

测试文件：`Conga Bright Performance.exs`（548 zone / 26 group），采样是单个
`Conga Bright_consolidated.caf`（ALAC，719 秒），输出 548 region / 505 个去重 FLAC / 12.1 MB。

测试机：4 vCPU（cgroup 限制），Rust release。**macOS 上请用 `--backends` 自查，数字会更好。**

| 模式 | 耗时 | 输出 |
| --- | --- | --- |
| `--format copy`（只解码 + 切片，不编码） | **0.49 s** | 解码 719 秒 ALAC ≈ 1500× 实时 |
| 默认（libflac 后端） | **0.78 s** | 12.10 MB |
| `--backend cli` | 1.17 s | 12.10 MB |
| `--backend builtin` | 2.17 s | 12.07 MB |
| 批量 14 个音色 / 7070 个采样 | **4.84 s / 169 MB** | 峰值内存 272 MB |

即 4 核约 **35 MB/s**。`convertWithMoss` 300–400 MB/晚 → 本项目**十几秒**。

### 为什么快

1. **consolidated 文件只解码一次**。zone 用 `(sampleStart, sampleEnd)` 帧区间指向同一个大文件；如果按 zone 逐个取音频，548 个 zone 就要把 719 秒的音频解码 548 遍。这里整文件只解一次，然后按帧区间在内存里切片。
2. **ALAC 并行解码**。ALAC 帧彼此独立，按 `pakt` 包表把包分成 N 组，rayon 多线程解码到预分配的交错缓冲。
3. **编码走 libFLAC**（见下一节），比纯 Rust 编码器快 **2.8×**。
4. **切片零拷贝 + 去重**：相同 `(文件, 起, 止)` 只编码一次；交错存储下 `[start, end)` 就是连续切片，直接喂给 `FLAC__stream_encoder_process_interleaved`。
5. 整个流程没有外部进程（libflac 后端）、没有临时 WAV 落盘。

> 正确性：输出与 `ffmpeg` 解码同一区间的 PCM **逐样本完全一致（max diff = 0.0）**，抽查 15 个切片一致。

## 5. 编码器：为什么用 libFLAC，能不能直接用 `flac` 命令

结论先说：**能，而且应该用**——但不是拿命令行做整条流水线，而是把 libFLAC 当库调用。

### 5.1 三种后端的实测差异

同一份真 24 bit 立体声（120 秒）：

| 编码方式 | 耗时 | 输出体积 |
| --- | --- | --- |
| libFLAC（`flac -5`） | **0.38 s** | 17.72 MB |
| libFLAC（`flac -8`） | 1.38 s | 17.57 MB |
| 纯 Rust flacenc（fast） | 0.92 s | 71.44 MB |
| 纯 Rust flacenc（normal） | 2.40 s | 71.43 MB |
| 纯 Rust flacenc（best） | 2.64 s | 71.43 MB |

差距不只是速度：**flacenc 在高熵音频上体积会膨胀到原始数据的 2 倍以上**（libFLAC 能压到 51%）。
原因是 flacenc 缺 wasted-bits 检测、rice 参数搜索也更弱。这个不是调参能解决的。

### 5.2 为什么是「动态加载 libFLAC」而不是「调 flac 命令」

| 方案 | 速度 | 代价 |
| --- | --- | --- |
| **动态加载 libFLAC**（默认） | 最快 | 需要 `brew install flac`；用 `dlopen`，不增加编译期依赖 |
| `flac` 子进程（管道） | 慢 30–50% | 每个采样一次 `fork`+`exec`（macOS 上 2–4 ms），548 个采样就是 1–2 秒纯启动开销 |
| 纯 Rust flacenc | 慢 2.8× | 体积还大 2 倍，仅作零依赖兜底 |

`--backend cli` 走的是「PCM 从 stdin 进、FLAC 从 stdout 出」的管道，不落临时文件，
所以它和 libflac 的差别只在进程启动成本：实测 0.78 s vs 1.17 s。

### 5.3 那为什么不用命令行做**解码**

`ffmpeg` / `afconvert` 单文件确实很快，但我们的场景是**一个 719 秒的 CAF 要切成 548 段**：

- 每条命令都要重新打开文件、seek 到文件中段、重建解码器状态；
- 548 次 `fork`+`exec` 的启动开销就有 1–2 秒（macOS 上更贵）；
- 而进程内解码一次只要 0.53 秒，还是多线程的。

所以架构是：**解码留在进程内并行，编码交给 libFLAC**。这样两头都拿到最优。

### 5.4 后端选择规则

`--backend auto`（默认）：

1. 能 `dlopen` 到 libFLAC → `libflac`
2. 否则 PATH 里有 `flac`（含 `/opt/homebrew/bin`、`/usr/local/bin`）→ `cli`
3. 否则 → `builtin`

运行中如果某个后端报错，会打印一次警告并**自动降级到内置编码器**，不会让整批转换失败。

## 6. 与 convertWithMoss 的输出逐项对比

拿同一个 `Conga Bright Performance.exs`（548 zone / 26 group / 505 个唯一采样区间）
两边各转一次，逐 region 核对：

| 项目 | convertWithMoss | exs2sfz | 结论 |
| --- | --- | --- | --- |
| region 数 | 548 | 548 | ✅ 一致 |
| 键位 + 力度组合 | 506 种 | 506 种 | ✅ 完全一致（集合差为空） |
| 音量 | 548 条 | 548 条 | ✅ 0 处不同 |
| 声像 | 548 条 | 548 条 | ✅ 0 处不同 |
| 切片区间 | `offset`/`end` 548 组 | 548 个切片的帧数 | ✅ 548/548 帧数完全吻合 |
| 采样组织 | 1 个 719 秒 FLAC + `offset`/`end` | 505 个去重后的独立切片 | 见下 |
| 排他组 | 无 | 26 处 `group=`/`off_by=` | 见下 |
| 同键位多组 | 全部 `seq_position=1` | 252 个 region 用 `seq_length` 轮循 | 见下 |
| 细调音 | 丢失 | `tune=50/40/30`（3 个 region） | 见下 |
| 根音写法 | `key=57` | `lokey`+`hikey`+`pitch_keycenter` | 等价，后者能表达跨键范围 |
| 全局段 | `polyphony=16` / `bend_up=200` | 同样写 `polyphony` / `bend_up` | 一致 |
| 包络 | 每条 `ampeg_sustain=100` | 只在非默认时写 `<global> ampeg_*` | 后者不产生 548 条冗余 |
| 滤波器 | 有（`fil_type`/`cutoff`/`resonance`） | 同样映射，另加 `fil_keytrack`/`fil_veltrack` | 见 10.2 |

### 6.1 采样组织方式

convertWithMoss 把整个 consolidated 文件转成**一个** 719 秒的 FLAC，所有 region 用
`offset`/`end` 指向文件中间。exs2sfz 把 505 个不重复的区间**切成独立文件**。

| | 单大文件 + offset | 独立切片（本项目） |
| --- | --- | --- |
| 播放器兼容性 | 依赖播放器支持大文件 seek | 任何 SFZ 播放器都能用 |
| 单次加载成本 | 第一次要解到文件头再 seek | 每个采样只解几十 KB |
| 文件数 | 1 | 505 |
| 体积 | 12.4 MB | 12.1 MB（区间去重） |

两者都符合 SFZ 规范；独立切片在 sfizz/Sforzando/ARIA 上更稳。

### 6.2 排他组（choke）

EXS 的 group 有 `exclusive` 字段（本音色里低音组 = 5、高音组 = 6，各 13 个 group），
语义与 SFZ 的 `group`/`off_by` 一致：同组内触发新音会切断旧音。convertWithMoss 没有输出，
exs2sfz 输出了。**如果你要逐 region 对齐 convertWithMoss，加 `--no-choke`。**

### 6.3 同键位多组（轮循）

本音色里 6 个键各有 `s1`/`s3` 两套取样变体（共 252 个 region 落在重叠的键位/力度上）。
convertWithMoss 给每条都写 `seq_position=1` 且不写 `seq_length` —— 按 SFZ 规范这两条的
触发条件都成立，播放器会**同时播放**两个变体，音量翻倍且相位打架。
exs2sfz 写成 `seq_length=2` + `seq_position=1/2`，交替触发。
若你的音色是"多话筒叠加"而非变体，加 `--no-round-robin` 恢复叠加。

### 6.4 对比过程中修掉的两个 bug

1. **音量/声像被覆盖**。原先 `<group>` 写 `volume=-12`、`<region>` 写 `volume=2`，
   看着像叠加成 -10 dB，但 SFZ 规范里 region 会**覆盖** group，实际生效的是 +2 dB
   ——比 convertWithMoss 响 12 dB。现在把两级音量/声像**先合计**再写进 region，
   group 段不再输出 `volume`/`pan`。
2. **`coarse_tune` 偏移错 1 字节**。读到的是 `tailTune` 而不是 `coarseTuning`，
   带粗调音的第三方音色会整体走音。本测试文件两者都是 0 所以没暴露。

## 7. EXS 格式：块类型、版本差异与 Logic 12 的资源库

### 7.1 块类型全表（含旧工具报「未知」的那几种）

二进制 `.exs` 是「84 字节头 + 变长内容」的块序列，小端魔数 `TBOS`/`JBOS`、大端 `SOBT`/`SOBJ`。
实测一个 548 zone 的音色共 **1695 个块**：

| 类型 | 字节 | 数量（实测） | 真实语义 | 本工具处理 |
| --- | --- | --- | --- | --- |
| 0x00 | 88 | 1 | instrument 头：zone/group/sample 数量 | 解析并交叉校验 |
| 0x01 | 148 | 548 | zone：映射、区间、循环、调音 | **完整解析**（含 96 字节之后的扩展区） |
| 0x02 | 140 | 26 | group：音量/声像/排他组/包络偏移 | 完整解析 |
| 0x03 | 600 | 548 | sample：路径、采样率、位深、帧数 | 完整解析 |
| 0x04 | 1108 | 1 | 乐器参数（包络/滤波/LFO/调制矩阵） | **解码为物理量**并写进 SFZ |
| 0x05 | 变长 | 0 | tagged records：不属于多采样的浮点记录 | 识别、跳过 |
| 0x07 | 48 | 20 | **音色显示名**：名字是鼓件名（`Conga High Open Tone` 等），内容全 0 | **识别**，名字用于 `--inspect` 与告警 |
| 0x08 | 4 | 2 | group 文件夹标记（`Conga Bright Low` / `High`），内容全 0 | 识别、跳过 |
| 0x0A | 变长 | 0 | bplist：Sampler 的界面布局 | 识别、跳过 |
| 0x0B | 1224 | 549 | **bplist：macOS 文件书签**（`CFileRef_URL` + `CFileRef_Bookmark_`） | **解析成采样完整路径**，作为定位的第一优先级 |

`Unknown EXS block type: 7 (Name: Conga High Open Tone, Size: 48)` 这句话来自旧版 convertWithMoss 的
`default` 分支。它其实不是错误：这些块**不携带任何映射数据**，只是 Logic 给鼓件起的显示名。
本工具识别它，把名字收集起来用于诊断，转换照常完成。

### 7.2 关于「Logic Pro 12.4 的新格式」

必须说清楚调研结论，避免过度承诺：

* `.exs` 的**文件结构在 12.x 没有公开的新块类型**。convertWithMoss 截至 2026-10-31 的最新提交，
  块类型仍只到 `0x0B`，与上表一致；我们覆盖同样的集合，并对任何新类型按长度安全跳过（不会中断）。
* Logic 12 真正的变化在**资源库组织方式**：Apple 把工厂音色、Patch、Apple Loops、采样合并进
  一个 `~/Music/Logic Pro Library.bundle`。这是本次适配的重点（见 7.5）。
* 新版本把 zone 块写到 **148 字节**、group 块 140 字节，末尾多出的是时间戳与扩展字段；
  旧解析器只读前 96 字节会丢掉 `flexSpeed`/`tailTune`/`coarseTuning` 之后的扩展区。

如果遇到本工具**未识别**的块，`--inspect` 会打印 `type N (0xNN): 数量 / 字节` 与 `未识别` 标记，
把那个文件发来就能继续逆向——这是目前唯一可靠的扩展方式。

### 7.3 组级包络/滤波偏移：字段位置已确认，取值要校验

EXS24 的 Group 窗口里有 Env1 Attack/Decay/Sustain/Release 与 Filter Cutoff/Resonance 的
「Offset」滑杆，文件里是 group 块偏移 56/60/64/68（u32）和 41/43（i8）。
字段位置用**三份真实音色**交叉核对过（见下表），逻辑 9/10 的 120 字节 group 与
Logic 12 的 140 字节 group 在这些位置完全对齐：

| 锚点字段 | group 偏移 | 旧版实测 | Logic 12 实测 |
| --- | --- | --- | --- |
| `volume` / `pan` | 0 / 1 | -12 / ±20 | -12 / ±20 |
| `exclusive` | 4 | 5 | 5 / 6（Low / High 两套） |
| `velFade` / `keyFade`（带 128 中心偏移） | 32 / 35 | 0 / 0 | 128 / 128 → 0 |
| `roundRobinGroupPos` | 80 | -1 | -1 |
| `startNote` / `endNote` | 88 / 89 | 0 / 127 | 0 / 127 |
| `env1Attack/Decay/Sustain/Release Offset` | 56 / 60 / 64 / 68 | 0 / 0 / 0 / 0 | 0 / 0 / 0 / **210** |

问题出在最后一个：Logic 12 把 **210（0xD2）**写进 release 字段，26 个组全是同一个值，
而 attack/decay/sustain 都是 0。210 不是 0..127 的曲线索引，26 个组又完全一致，
只能是未使用的脏数据，不是「每个组都把 release 抬高 210」。

所以实现上是：**字段照读，但只接受 −127..127**，越界的按「未设置」处理，
并在 SFZ 里写一行说明（`--inspect` 里会标 `(越界，已忽略)`）。
合法的偏移则换算成该组的绝对包络写进对应的 `<group>` 段——换算必须在
**原始 0..127 参数**上做加法，因为曲线是 `10*(p/127)^4`：
release 从 0 加到 21 是 0→0.05 s，从 100 加到 121 却是 3.1→7.4 s，加在秒上会完全错位。

### 7.4 读到了但没有映射的字段（诚实清单）

| 字段 | 位置 | 不映射的原因 |
| --- | --- | --- |
| `flexSpeed` / `flexOptions` | zone 偏移 77–78 | Logic 的 Flex Time 变速，SFZ 无对应概念 |
| `tailTune` | zone 偏移 79 | 尾音微调，SFZ 无独立尾音通道 |
| `loopEqualPower` | zone loopOptions bit1 | SFZ 的 `loop_crossfade` 不区分等功率/等增益曲线 |
| LFO rate | params `0x3D`/`0x3F`/`0xA7` | 0..127 是私有曲线索引，无标定表；写错会让颤音速度离谱 |
| `AMP_VELOCITY_CURVE` | params `0x183` | 曲线形状参数，换算规则未标定 |
| master volume | params `0x07` | SFZ 里 `<global> volume` 会被 region 覆盖，写进去反而错位；已在 SFZ 注释里标明数值 |

其中 LFO 是唯一「明显缺失」的高级功能。选择不写而不是猜：SFZ 的 `lfo01_rate` 是 Hz，
EXS 的 98 到底是 1 Hz 还是 12.6 Hz 无法从文件本身判断，猜错比不写更糟。

### 7.5 Logic Pro 12 的 `Logic Pro Library.bundle`

从 Logic Pro 12 / MainStage 4 起，工厂内容全部收进一个 bundle。关键事实：

* `Logic Pro Library.bundle` **本质仍是目录**（Finder 里「显示包内容」即可），不是磁盘映像，
  **不需要挂载或解密**；
* 内部结构：`Plug-In Settings/Sampler/`（`.exs`）、`Samples/`（CAF/AIF/AAZ）、`Patches/`；
* 用户自己的音色仍在 `~/Music/Audio Music Apps/`，采样可能已经指向 bundle 里的 `Samples/`。

因此本工具把下面这些路径加入**默认采样根目录**（存在才加）：

```
~/Music/Logic Pro Library.bundle
~/Music/Audio Music Apps
~/Library/Application Support/Logic
~/Library/Application Support/com.apple.musicapps.content
/Library/Application Support/Logic
```

实测两种布局都能自动命中：

| 布局 | 结果 |
| --- | --- |
| exs 与 caf 都在 bundle 内（不同子树） | 548 region / 505 采样 ✅ |
| exs 在 `Audio Music Apps`、caf 在 bundle 的 `Samples/` | 548 region / 505 采样 ✅ |

遍历时会跳过 `.git`、`.Trash`、`node_modules`、`__MACOSX` 等目录，避免在主目录上白扫。

---

## 8. 支持的输入

### 8.1 二进制 `.exs`（Logic 原生）

块头 84 字节：

| 偏移 | 长度 | 含义 |
| --- | --- | --- |
| 0 | 1 | 字节序：0=大端，1=小端 |
| 1 | 2 | 版本（1, 0） |
| 3 | 1 | 类型（低 4 位）+ 标志位（0x40/0x80） |
| 4 | 4 | 内容长度（大端变体需屏蔽 bit15） |
| 8 | 4 | 块索引 |
| 12 | 4 | 标志 |
| 16 | 4 | 魔数 `TBOS`/`JBOS`（小端）或 `SOBT`/`SOBJ`（大端） |
| 20 | 64 | 名称（0 截断，非 UTF-8 按 MacRoman 解码） |

zone 块（148 字节）已读字段：

| 偏移 | 字段 | 偏移 | 字段 |
| --- | --- | --- | --- |
| 0 | 选项位：one-shot / pitch / reverse / velRange / output | 20–27 | loopStart / loopEnd |
| 1 | 根音 key | 28–31 | loopCrossfade（ms） |
| 2 | fineTune（±99 音分） | 32 | loopTune |
| 3 | pan（±50） | 33 | loop 选项位：on / equalPower / playToEndOnRelease |
| 4 | volumeAdjust（dB） | 34 | loopDirection（0 前 / 1 后 / 2 交替） |
| 5 | volumeScale | 78 | flexSpeed |
| 6–7 | keyLow / keyHigh | 79 | tailTune |
| 9–10 | velocityLow / High | **80** | **coarseTuning** |
| 12–19 | sampleStart / sampleEnd | 82 | output |
| — | — | 88 / 92 | groupIndex / sampleIndex |

> 注意 `coarseTuning` 在 **80**（77 `flexOptions`、78 `flexSpeed`、79 `tailTune`、81 保留）。
> 偏移错 1 字节会让带粗调音的第三方库整体走音，本工具已按 CWM 的读取顺序核对。

### 8.2 文本格式 `.exs`

第三方音色库常见的行式写法，尽力解析 `Instrument:`、`Group N`、`Zone N`、`Key Range`、`Vel Range`、`Sample:`、`Loop Start/End`、`Tune`、`Volume`、`Pan`。

### 8.3 音频

| 容器 | 编解码 | 说明 |
| --- | --- | --- |
| CAF | ALAC、AAC-LC、LPCM（8/16/24/32bit int，32/64bit float，大小端，交错/非交错） | 自研容器解析（`desc`/`kuki`/`pakt`/`data`）；ALAC 分组并行解码；AAC 走 symphonia（`kuki` 里的 ESDS 取 AudioSpecificConfig）；LPCM 分支有 8 项单元测试 |
| WAV | PCM 8/16/24/32、float32/64、A-law、µ-law | 自研容器解析（见 8.5） |
| AIFF / AIFF-C | PCM 大端、`sowt` 小端、float、A-law、µ-law | 自研容器解析（见 8.5） |
| FLAC | —— | symphonia |

对 `_consolidated.caf` 这类"整段打包"的采样，按 zone 的帧区间切片导出，不复制整段。

### 8.4 时间轴：priming / remainder 必须裁掉

CAF 的 `pakt` 里除了包表还有三个数：`priming`（编码器延迟）、`remainder`（尾部填充）、`num_valid_frames`（有效帧数）。
Logic 通过 ExtAudioFile 读文件时看到的是**裁掉这两头之后**的音轨，**EXS 里 zone 的 `start`/`end` 就是基于这个时间轴**。

实测 `Chinese Kit_consolidated.caf`（AAC-LC 44.1k 单声道，22881 个包）：

| 项 | 值 |
| --- | --- |
| 包帧合计 | 23430144（= 22881 × 1024） |
| priming / remainder | 2112 / 960 |
| num_valid_frames | 23427072 |

`2112` 正是 Apple AAC 编码器的延迟。如果照搬不裁，**每个采样都会整体早 48 ms**，打击乐的瞬态直接被切掉。
所以解码后统一按 `[priming, priming + valid)` 裁剪；ALAC 的原厂文件 priming 恒为 0，行为不变（该路径输出与 0.2.2 逐字节一致）。

怎么验证这个裁剪是对的：拿同一文件与 ffmpeg 解码结果逐样本比对，
裁剪后两边**帧数完全相同（23427072）、平均差 0.47 LSB、最大差 1**，即解码是逐样本一致的；
而未裁剪时整段音频相对参考流偏移恰好 2112 帧——这就是 priming 的物理量。

### 8.5 为什么 WAV / AIFF 不用 symphonia

这两个容器本来应该是最简单的，但 symphonia 0.5 在两处过于严格，而 Logic 的采样库里**大量**存在这两种写法：

| 写法 | symphonia 的反应 | 实际 |
| --- | --- | --- |
| AIFF 的 `SSND` 块 `offset` / `blockSize` 非 0（AIFF 规范允许） | `No support for AIFF block-aligned data`，整份放弃 | 音频数据完好，offset 只是数据起点 |
| 某个 chunk 声明的长度大于 RIFF 父块（Logic 老文件常见，例如 `LIST` 写着 2 GB） | `chunk length exceeds parent (list) chunk length` | 后面的 `data` 块其实是好的 |

一份 899 个音色的库里，这两类合计造成 **1057 处解码失败、22 个音色完全没声音**。
所以现在 WAV / AIFF 走自研解析：

- 长度不可信时以**文件实际长度**为界，并在异常 chunk 之后按 2 字节对齐**重新寻找下一个合法块头**（只认已知 chunk id + 长度合理，避免把音频数据里的 `data` 字样误判）；
- AIFF 正确处理 `SSND.offset`，并支持 AIFF-C 的 `sowt`（小端 PCM）；
- 采样率用 AIFF 的 80 位 Extended 浮点正确还原；
- 解不了的编码（ADPCM、MP3）**回退 symphonia**，错误信息里同时给出两边的原因。

自研部分只做「容器 + PCM 转换」，实测与 ffmpeg 解码结果逐样本一致（16/24 位最大差 0，float32 差 1 LSB）。

## 9. 采样定位

EXS 里存的是 macOS 绝对路径（例如 `/Library/Application Support/com.apple.musicapps.legacycontent/Samples/...`），
在别的机器/别的目录结构下必然失效。定位顺序：

0. **type 11 书签**（Logic 12）：`CFileRef_URL` 里的绝对路径直接命中；
   若整库搬家，再用该路径的尾部 2–5 级去各采样根下试拼；
1. 绝对/相对路径直接命中；
2. 文件名精确匹配（NFD/NFC 归一化后，macOS 返回 NFD、EXS 里常是 NFC）；
3. 换扩展名、去掉 `_consolidated` 后缀（`.caf`/`.aif`/`.aiff`/`.wav`/`.flac`/…）；
4. 规范化（只保留字母数字）匹配；
5. 编辑距离 ≤ 2 的模糊匹配。

第 0 级为什么重要：Logic 12 的 sample 块只有 256 字节存路径，实测**只写到了目录**
（`.../Drums & Percussion/Percussion`），文件名靠另一个 256 字节字段；
一旦那里是空的或截断，就只剩书签可靠。实测该音色 548/548 个采样都拿到了书签路径。

索引范围默认覆盖第 7.5 节列出的 Logic 标准路径；`--sample-root` 可显式指定。
报告里会统计每种匹配方式命中了多少个 zone，方便确认有没有误匹配。

**找不到的时候，先分清是哪一类。** 报告里 `missing` 有三类来源：五级匹配全落空、sample 块越界、
文件找到但解码失败。其中「全落空」还要再看一层：

| 记录路径 | 含义 | 怎么办 |
| --- | --- | --- |
| `/Library/Application Support/com.apple.musicapps.legacycontent/…` | Logic 的**可选附加内容**（老采样包），没下载时整套文件都不在硬盘上 | 打开 Logic →「下载附加内容」，或用 `--sample-root` 指到它的实际位置 |
| `/Library/Application Support/Logic/EXS Factory Samples/…` | 旧版 Logic 的安装位置（现在已并入 bundle） | 同上 |
| `<bundle>/Samples/…` 且文件名对得上 | 文件缺失或命名不一致 | 汇总里会按目录列出，整目录缺失通常是包不完整 |

汇总现在会同时按**文件名**和**目录**归并，一眼能看出是「缺几个文件」还是「缺一整个内容包」：

```
缺失采样引用: 454 处
缺失的文件（按引用的 zone 数排序）：
  - Arcing Drone_consolidated.caf　1 个 zone
缺失集中在这些目录（按 zone 数排序）：
  - Textures/Drones　24 个 zone
  - Textures/FX　392 个 zone
```

## 10. SFZ 映射

### 10.1 基础映射

| EXS | SFZ |
| --- | --- |
| zone.key / keyLow / keyHigh | `pitch_keycenter` / `lokey` / `hikey` |
| velocityLow / High | `lovel` / `hivel` |
| coarseTune + fineTune | `tune`（音分） |
| zone 音量 / 声像 | `volume`（dB）/ `pan`（×2 → -100..100） |
| group 音量/声像 | 与 zone 值**合计**后写进 region（region 会覆盖 group，不能分两处写） |
| group 排他组 | `group=N` + `off_by=N`（鼓组 choke） |
| one-shot | `loop_mode=one_shot` |
| loop 开关 + start/end/crossfade | `loop_mode=loop_continuous` + `loop_start`/`loop_end`/`loop_crossfade` |
| loopDirection = 2 | `loop_type=alternate`（交替循环） |
| playToEndOnRelease | `loop_mode=loop_sustain`（松键停止循环） |
| 关闭音高跟随 | `pitch_keytrack=0` |
| 反向 | `direction=reverse` |
| 同键位多个 group（`s1`/`s3`） | `seq_length` + `seq_position` 轮循，避免叠加 |

### 10.2 乐器级参数（新增）

| EXS 参数 | SFZ opcode | 换算 |
| --- | --- | --- |
| ENV1 的 delay/attack/hold/decay/release | `ampeg_delay/attack/hold/decay/release` | `10*(p/127)^4` 秒 |
| ENV1 sustain（0..127） | `ampeg_sustain` | ×100/127 → 0..100 |
| ENV1 的低力度 attack | `ampeg_vel2attack` | `attack(low) - attack(high)` 秒 |
| ENV1 attack 曲线 | `ampeg_attack_shape` | `curve/99*10`，clamp ±10 |
| ENV1_VEL_SENS（-60..0） | `amp_veltrack` | `-v/60*100` |
| VOLUME_KEYSCALE（0..1000） | `amp_keytrack` | `/1000`，即 100% = 1 dB/key |
| FILTER1 toggle/type | `fil_type` | 0/1/2/3→lpf_4p/4p/2p/1p，4→hpf_2p，5→bpf_2p |
| FILTER1_CUTOFF（0..1000） | `cutoff` | `p/1000*20000` Hz；≥995 视为全开不写 |
| FILTER1_RESO（0..1000） | `resonance` | `p/1000*40` dB |
| FILTER1_KEYTRACK | `fil_keytrack` | `p/1000*100` 音分/键 |
| mod: velocity → cutoff | `fil_veltrack` | `amount/1000*9600` 音分 |
| mod: ENV2 → cutoff | `fileg_depth` + `fileg_*` | `amount/1000*9600` 音分；仅在该路由存在时输出 |
| PITCH_BEND_UP / DOWN | `bend_up` / `bend_down` | 半音×100；`-1` 表示与 up 联动 |
| group `env1*Offset`（56–68） | 该组 `<group>` 里的 `ampeg_*` | 加在原始 0..127 上再按曲线换算；越界（如 210）忽略 |
| group `cutoffOffset` / `resonanceOffset`（41/43） | 该组 `<group>` 里的 `cutoff` / `resonance` | 直接加在 0..1000 归一值上 |
| POLYPHONY_VOICES | `polyphony` | 直接 |
| MONO_LEGATO | `polyphony=1` | SFZ 无 portamento opcode |
| TRANSPOSE + COARSE/FINE_TUNE | `transpose` + `tune` | 半音 / 音分 |
| group releaseTrigger | `trigger=release` | 松键触发 |

`<global>` 段只在有实际内容时才输出，避免给 one-shot 打击乐写一堆默认值。

### 10.3 换算公式的依据

包络时间不是线性表，是**四次方曲线**：

```
seconds = 10 * (parameter / 127)^4
```

这不是猜的。convertWithMoss 用 Logic 参考音色标定了 6 个点（19→5 ms、27→20 ms、53→303 ms、
71→977 ms、94→3 s、127→10 s），四点拟合误差 <3%。如果按线性读，7.5 ms 的 attack 会变成
1.65 秒，音符会「慢慢淡入」到听不见。本工具内置了这个公式，并有单元测试守着这 6 个点
（`src/exs/params.rs::envelope_curve_matches_reference_points`）。

滤波器与键跟踪的系数则直接对齐 convertWithMoss 的 SFZ 输出（`amp_keytrack` 100% = 1 dB/key、
`fil_keytrack` 100 = 1:1 跟随、`fileg_depth`/`fil_veltrack` 满量程 9600 音分），
这样两个工具转同一个音色时音量与滤波行为一致。

### 10.4 示例

真实输出（鼓音色，ENV1 全默认所以不写 `ampeg_*`）：

```sfz
<global>
// Logic master volume -6 dB 未写入（SFZ 里会与 region 音量叠加规则冲突），需要时手动调 volume
// 26 个组的包络偏移字段越界（例：0/0/0/210），已按“未设置”忽略；Logic 12 会在 release 字段写常量 210，那不是可用的偏移量
polyphony=16
bend_up=200

<group>
group_label="~Conga Bright Low:tb_basstone"
group=5
off_by=5

<region> sample=samples/0001_tb_basstone_k57_1-6.flac lokey=57 hikey=57 pitch_keycenter=57 lovel=1 hivel=6 volume=-10 pan=-40 pitch_keytrack=0 loop_mode=one_shot
```

组级偏移合法时的写法（这一段来自合成测试音色：组 0 的 decay 偏移 +53、release 偏移 +71，
基值都是 0，于是这一组的包络被拉长成 303 ms / 977 ms，其它组不受影响）：

```sfz
<group>
group_label=~Test:g0
ampeg_delay=0
ampeg_attack=0
ampeg_decay=0.303
ampeg_sustain=100
ampeg_release=0.977
```

带包络与滤波的音色（把同一文件的参数改写成 attack=0.098s / decay=0.498s / sustain=79% /
release=0.352s、LPF 12.8 kHz、共振 12.8 dB、键跟踪 60 音分/键）：

```sfz
<global>
// 26 个组的包络偏移字段越界（例：0/0/0/210），已按“未设置”忽略；Logic 12 会在 release 字段写常量 210，那不是可用的偏移量
polyphony=16
bend_up=200
amp_veltrack=75
amp_keytrack=0.5
ampeg_delay=0
ampeg_attack=0.098
ampeg_decay=0.498
ampeg_sustain=78.74
ampeg_release=0.352
fil_type=lpf_4p
cutoff=12800
resonance=12.8
fil_keytrack=60
```

兼容 sfizz / Sforzando / ARIA 系播放器。`pitch_keytrack`、`loop_type`、`fil_keytrack` 等属于
扩展 opcode，不支持的播放器会忽略（不会报错）。刻意不写 `<control> default_path=`，
避免和带目录的 `sample=` 拼成双层路径。

## 11. 校验

```bash
# 结构校验：采样存在性、opcode 拼写、键位/力度覆盖、循环点、轮循序号
python3 tools/validate_sfz.py "sfz_out/Conga_Bright_Performance/Conga_Bright_Performance.sfz" --audio

# 写后逐帧校验
./target/release/exs2sfz xxx.exs --verify

# 看编码后端
./target/release/exs2sfz --backends

# 看一个 exs 的块结构、包络、滤波器、调制矩阵
./target/release/exs2sfz --inspect xxx.exs
```

`--inspect` 现在会输出：

```
--- 乐器级参数 ---
volume=-6 dB  pan=0  transpose=0  tune=0semi+0cent  polyphony=16  mono_legato=false
bend_up=200cent  bend_down=0cent  amp_veltrack=75%  amp_keytrack=0.5 dB/key
ENV1 (amp)   : delay=0.0000s attack=0.0984s hold=0.0000s decay=0.4982s sustain=78.7% ...
ENV2 (filter): ...
filter: lpf_4p cutoff=12800 Hz (raw 640‰) reso=12.8 dB keytrack=60 cent/key ...
--- 块类型 ---
type  7 (0x07):    20 个 /       960 字节  音色显示名（内容为空，已识别）
type 11 (0x0B):   549 个 /    672268 字节  bplist：macOS 文件书签（含采样真实路径）
书签路径: 548/548 个采样有 type 11 书签，例: "/Library/Application Support/.../Conga Bright_consolidated.caf"
```

`cargo test` 覆盖 57 项：包络曲线 6 个标定点、参数解码、空格调制槽、bplist 解析与 URL 解码、
WAV / AIFF 的 SSND 偏移、越界 RIFF 长度、extensible 子格式、A-law/µ-law 表、24 位符号扩展、
书签兜底定位、组级偏移（含 210 越界被忽略）、LPCM CAF 的 8/16/24/32 位与浮点/大小端/非交错、
AAC 解码（含真实 Logic 文件的 ESDS → ASC 提取与 priming 裁剪）、
内存门控（额度随数据存活、`try_acquire` 不阻塞、排队线程计数）、
**`pakt` 排在 `data` 之后仍能读到帧数**（估算bug 的回归）、
进度槽与被卡住时的现场报告、coarseTune 偏移 80 与 tailTune 偏移 79 不能混淆等。

### 11.1 容错：一个坏文件不能拖垮整批

批量跑 892 个音色时，「某个音色炸掉导致整晚白跑」的代价远大于「跳过那一个」。所以：

| 情况 | 行为 |
| --- | --- |
| 采样缺失 / 解码报错 | 记进该音色的 `missing`，其余区域照常输出 |
| 转换成内部 panic | `catch_unwind` 把它变成该音色的失败项，**批处理继续**，并写进 `--report` 的 JSON |
| 一个采样解码时 panic 过 | 缓存锁容忍毒化（`lock().unwrap_or_else(|e| e.into_inner())`），不会连锁失败 |
| EXS 解析出 0 个 zone | 直接判失败（`EXS 里没有任何 zone / sample`），而不是产出一个空 SFZ 假装成功 |
| 某个音色 0 region | 进度行下面直接跟一行原因，汇总里再单列一遍，不用翻报告 |

进度输出长这样：

```
[230/892] Taiko Drums -> 0 regions, 0 采样, 0 KB, 0.06s, 缺失 1
    └ 没有可用区域，首个原因: zone 0: 找不到采样 "Taiko 01.caf"（EXS 记录路径: /Library/...）

================ 汇总 ================
音色: 890 个成功 / 2 个失败 / 0 个已存在跳过
0 区域的音色: 1 个
  - Taiko Drums：zone 0: 找不到采样 "Taiko 01.caf" ...
失败音色: 2 个
  - /path/Broken.exs：EXS 里没有任何 zone / sample（文件可能被截断或损坏）
```

### 11.2 卡住了怎么办：进度探针与内存门控

批量跑几十分钟时最容易遇到的问题是「屏幕突然静止」。静止有三种原因，以前分不清，
现在工具自己会说：

```
⏳ 22s 没有进展，仍在处理 1 个：
    · Chinese Kit　解码 1/1 Chinese Kit_consolidated.caf（源 7.5 MB，峰值约 63 MB）（本步 22.4s / 共 22.5s）
    诊断：2 个解码在等内存额度 —— 已用 340 MB / 预算 4096 MB。这是限流不是死锁，前面的音色编码完释放额度就会继续
```

做法是每个音色登记一个 **slot**，转换过程中不断更新阶段文字（`解析 EXS` → `定位采样` →
`解码 1/1 xxx.caf` → `编码 128/536` → `写 SFZ`）；后台看门狗发现超过 `--stall-warn`
（默认 15 秒）没有任何阶段推进，就把整张表连同**门控状态**和**整机 CPU 占用**打出来。

| 看到什么 | 说明 | 该做什么 |
| --- | --- | --- |
| `N 个解码在等内存额度` | 正常的限流，不是死锁 | 不用管；想快就加大 `--mem-mb`，或减小 `-j` |
| `CPU < 25%` 且没有等额度 | 卡在磁盘读取 | 检查 iCloud 占位文件、休眠的外置盘、网络卷 |
| `CPU > 85%` | 在解码/编码，大文件属正常 | 让它跑，或用 `--stall-warn 0` 关提示 |

同时把「一个文件把机器打死」这条路径堵掉：

| 风险 | 处理 |
| --- | --- |
| 几个 GB 的 consolidated CAF 同时解码 | 解码前只读文件头估算峰值（`desc` + `pakt` 的 `valid_frames`），向 `MemGate` 申请额度；总量不超过 `--mem-mb`（默认按物理内存 1/3，2048–16384） |
| 单个文件就超过预算 | 允许它**独占**运行（等在飞的解码结束），既不 OOM 也不会永远排队 |
| 解码期间「原始字节 + 解码结果」两份并存 | 估算时两份都算进去，所以门控拦得住真实峰值 |
| 超大文件赖在缓存里 | 超过缓存上限一半的单文件不进缓存，免得把别人的额度吃光、逼着反复重解码 |
| 上千个 zone 全指向同一个找不到的文件 | 解析结果按「exs 目录 + 引用」记忆化；模糊匹配加预算上限（最多 3000 次编辑距离），不再出现「一个缺失采样拖几分钟」 |
| 卡在慢盘/网络卷上的读取（读不动也中断不了） | 可选 `--instrument-timeout <SEC>`：单个音色跑超时就丢下它继续后面的，报错里写明原因，不会拖死整批 |

#### 两个记账错误（0.2.4 的「CPU 0%、五个音色同时卡死」）

现象是批量跑到一半，整机 CPU 掉到 0%、5 个音色同时停在 `解码 12/12` 或 `编码 1703/1703`，
一分钟都不动，只有 Ctrl-C 能停。根因是两个独立的记账错误叠加：

**① 许可归还太早。** 旧实现在 `decode()` 一返回就 `drop(permit)`，但 `AudioData`（一个
consolidated 就是 1–2 GB）还要被切片、还要被整个编码阶段引用。门控以为内存空了、继续放行
下一批，实际驻留内存早已远超预算 —— macOS 开始 swap，所有线程一起等页入，CPU 掉到 0%。
现在许可和数据绑在同一个 `Arc<Gated>` 上：**只要还有一个引用活着就继续记账**，最后一个引用
消失才归还。记账和真实占用严格一一对应。

**② 估算把字节当帧数。** `pakt`（包表）排在 `data` 之后是 Logic 和 ffmpeg 的常态写法，
旧代码遇到 `data` 就 `break`，于是读不到 `valid_frames`，落到「按压缩比猜」的兜底分支 ——
而那段兜底把 `data_len * 4` 当成**帧数**再乘回 `ch * 4`，净放大 32 倍。一个 66 MB 的
ALAC 被估成 2196 MB，门控据此认定「一个音色要 2 GB」，三个就撑爆预算，后面全部排队。
现在扫完整个 chunk 链再取包表，兜底也改成「宁可估大」（估小会放行过量解码、把机器打进
swap，比排队慢得多）。

**③ 别在 rayon 的 worker 上等。** 等待额度是一次可能持续几十秒的阻塞调用。旧实现里
「音色级 → 文件级 → ALAC 分组级」三层都是 rayon `par_iter`，worker 一阻塞就偷不了任务，
几个大文件同时等就把整个池子锁死，连正在解码的线程都拿不到帮手 —— 这是真死锁。
现在音色级和文件级都改用独立 OS 线程，阻塞在条件变量上的系统线程不消耗 CPU、不影响任何人。

#### 内存不再随文件数累积（0.2.6）

旧流程是「先把所有文件解码进内存 → 统一切片 → 统一编码」。一个 bass 音色 3 个文件就是 11 GB，
6 个音色并发轻轻松松 14 GB+，机器一半内存被占着，还反过来拖慢所有磁盘和编码动作。

现在是逐文件流式：

1. 只读文件头（`desc` + `pakt`），拿长度、声道、采样率 —— 毫秒级，不碰 `data`；
2. 用这个长度把每个 zone 的区间和输出文件名**先**定好；
3. 按文件分组：解码 1 个文件 → 切出它所有的切片 → 编码写盘 → **立刻释放这块几 GB 的缓冲** → 下一个。

峰值 = 同时解码的文件量（由 `--mem-mb` 控制），不再是所有文件之和。实测 6 个 10 分钟 ALAC：

| | 峰值 RSS | 耗时 |
| --- | --- | --- |
| 全解码再切片 | 1018 MB | 2.10 s |
| 逐文件流式 | **542 MB** | **1.21 s** |

批量跑整晚的推荐姿势：

```bash
./target/release/exs2sfz "$HOME/Music/Logic Pro Library.bundle" -o sfz_out \
  --skip-existing --stall-warn 15 --instrument-timeout 600 2>&1 | tee run.log
```

万一又出现「半天不动」，`run.log` 里会直接写清楚是哪个音色、卡在解码还是编码、
是在等内存还是在等磁盘。

## 12. 已知限制
- **AAC 只支持 LC、单/双声道**：symphonia 的 AAC 解码器不支持 HE-AAC / SBR / 多声道，
  遇到会明确报「创建 AAC 解码器失败」。Logic 的压缩采样用的是 LC，实际影响面很小。
- **`.m4a` 里一个 ADTS 包多帧的 AAC 不支持**（symphonia 报 `only 1 aac frame per adts packet is supported`）。
  这类文件只出现在 Logic 的 Demo 工程媒体里，不属于采样库；示例曲目的素材转不出来是预期的。
- **AIFF-C 的 `ima4`（IMA 4:1 ADPCM）不支持**：自研解析会明确报出压缩类型并回退 symphonia，
  两边都解不了时错误里会写清楚是哪一种压缩。Logic 现在的采样都是 PCM，老库若命中会如实报错。
- **LFO 与力度曲线不写进 SFZ**（原因见 7.4）。这是有意的取舍：EXS 的速率是私有曲线索引，
  猜错会让颤音速度离谱。`--inspect` 会打印原始值，需要时手动补 `lfo01_*`。
- **master volume 不写**：`<global> volume` 会被 region 覆盖，写进去会造成音量错位。
  数值已写进 SFZ 注释，需要时整体调 `volume`。
- group 级 `cutoffOffset` / 包络偏移**已映射**，但只接受 −127..127 的取值：Logic 12 会在
  release 字段写常量 210（26 个组全一样，attack/decay/sustain 都是 0），这一份按「未设置」处理，
  并在 SFZ 注释里说明。合法偏移会写进对应 `<group>` 段（见 7.3）。
- type 11 书签只取 `CFileRef_URL`；`CFileRef_Bookmark_` 里的卷 UUID、inode 不解析
  （路径已经够用，解析 bookmark 的嵌套结构没有收益）。
- 文本 `.exs` 为尽力解析，字段覆盖不完整。
- 反向（`direction=reverse`）与交替循环依赖播放器支持。
- `--format copy` 保留原始格式，播放器若不支持 CAF 则无法直接使用（此时请用默认的 `flac`）。
- 若 zone 未给出采样区间且该文件被多个 zone 共用，会跳过并告警，避免把整段 12 分钟音频写成 500 份。
- **同键位多组 → 轮循**是启发式判断：同一键位/力度被多个 group 覆盖，通常是取样变体
  （本测试音色里 6 个键各有 `s1`/`s3` 两套共 252 个 region）。若是"多话筒叠加"，请加 `--no-round-robin`。
- 未在 macOS 实机验证过性能数字（本文数据来自 Linux x86 4 核）。`--backends` 和 `-q` 可以在你的机器上复现。
- Logic 12 的 bundle 布局按 Apple 文档与实测目录结构适配；若你的 bundle 在非常规位置，
  用 `--sample-root` 指到 bundle 根即可。

## 13. 代码结构

```
src/
├── main.rs            CLI（后端选择、macOS QoS、bundle 默认路径、inspect、看门狗）
├── exs/
│   ├── block.rs       块读取（大小端、MacRoman 名字、未知块跳过）
│   ├── parse.rs       二进制解析（instrument/zone/group/sample/params）
│   ├── params.rs      参数 ID → 物理量（包络曲线、滤波器、弯音、调制矩阵、组级偏移）
│   ├── bplist.rs      最小 bplist00 读取（type 11 书签 → 采样完整路径）
│   ├── text.rs        文本格式解析
│   └── model.rs       与容器无关的数据模型
├── audio/
│   ├── caf.rs         CAF 容器（alac / aac / lpcm）+ ESDS→ASC + priming 裁剪 + 体积估算
│   ├── wave.rs        WAV 容器（容错 chunk 长度、extensible、越界恢复）
│   ├── aiff.rs        AIFF/AIFF-C（SSND offset、sowt、80 位扩展浮点采样率）
│   ├── pcm.rs         交错 PCM → i32（位深/字节序/符号/A-law/µ-law 共用一套）
│   ├── decode.rs      统一解码入口（CAF/WAV/AIFF 自研，其余走 symphonia）
│   ├── memgate.rs     解码内存门控（超预算的大文件独占跑）
│   ├── flac_sys.rs    dlopen libFLAC，进程内编码（默认后端）
│   ├── flac_cli.rs    flac 子进程 + PCM 管道（二级后端）
│   └── flac.rs        后端选择、内置 flacenc、STREAMINFO 修正、WAV 写出
├── progress.rs        进度登记 + 卡顿看门狗（卡住时自报「谁、卡在哪、CPU 多少」）
├── resolve.rs         采样索引与六级匹配（书签 → 精确 → 换扩展名 → 规范化 → 模糊）
├── sfz.rs             SFZ 文本生成（global/group/region 三段）
└── convert.rs         流水线：只读头定区间 -> 逐文件解码/切片/编码/释放 -> SFZ
tools/validate_sfz.py  SFZ 校验脚本（含 opcode 白名单）
tests/pipeline.rs      端到端测试
```

> 细节：`flacenc` 会把 STREAMINFO 的 min block size 写成最后一帧的块长，而 libFLAC 对定长块流的惯例是 `min == max`。部分解码器（symphonia、部分硬件）会因此按变长块流解析而失败，所以编码后统一把 `min` 改成 `max`（`audio/flac.rs::normalize_streaminfo`）。

## 14. 协议

MITNC-1.0，见 [LICENSE](LICENSE)。

```
Copyright (c) 2026 exs2sfz contributors
```

用这个工具转出来的 SFZ 与 FLAC 属于你自己的音频内容，与本文的代码协议无关；
但**原始采样与音色库的授权仍受各自的最终用户协议约束**，尤其是 Logic 内置的工厂内容——
自用转换没问题，再分发前请先确认 Apple 的条款。
