#!/usr/bin/env python3
"""SFZ 输出校验工具。

检查 exs2sfz 生成的 SFZ 是否自洽：
  * 每个 region 引用的采样文件是否存在
  * opcode 是否都是合法名称（拼错会被播放器静默忽略）
  * 键位/力度范围是否合法、是否覆盖 0-127
  * loop_start / loop_end 是否在采样长度内
  * seq_position 是否超出 seq_length
  * 可选：实际解码采样，比对 region 期望长度

用法：
  python3 tools/validate_sfz.py out/音色目录/音色.sfz [--audio]
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from collections import defaultdict

OPCODE_RE = re.compile(r"(\w+)=((?:\"[^\"]*\")|\S+)")

# 本工具会写出的 opcode（含 SFZ v1/v2 与 sfizz 常用扩展）
KNOWN_OPCODES = {
    # 控制
    "default_path", "polyphony",
    # 区域
    "sample", "offset", "end", "lokey", "hikey", "key", "pitch_keycenter",
    "lovel", "hivel", "volume", "pan", "tune", "transpose", "pitch_keytrack",
    "direction", "trigger", "group", "off_by", "group_label",
    # 循环
    "loop_mode", "loop_start", "loop_end", "loop_crossfade", "loop_type",
    # 轮循
    "seq_length", "seq_position",
    # 弯音
    "bend_up", "bend_down",
    # 音量包络
    "ampeg_delay", "ampeg_attack", "ampeg_hold", "ampeg_decay", "ampeg_sustain",
    "ampeg_release", "ampeg_vel2attack", "ampeg_attack_shape", "ampeg_decay_shape",
    "ampeg_release_shape", "ampeg_start",
    # 滤波包络
    "fileg_delay", "fileg_attack", "fileg_hold", "fileg_decay", "fileg_sustain",
    "fileg_release", "fileg_depth", "fileg_attack_shape", "fileg_decay_shape",
    "fileg_release_shape", "fileg_start",
    # 滤波器
    "cutoff", "resonance", "fil_type", "fil_keytrack", "fil_veltrack",
    "fil_keycenter", "cutoff_oncc1",
    # 放大器
    "amp_veltrack", "amp_keytrack", "amp_keycenter", "amp_velcurve_127",
    # 开关
    "sw_last", "sw_label", "sw_lokey", "sw_hikey",
}

VALID_TRIGGERS = {"attack", "release", "first", "legato"}
VALID_LOOP_MODES = {"no_loop", "one_shot", "loop_continuous", "loop_sustain"}
VALID_DIRECTIONS = {"forward", "reverse"}
VALID_LOOP_TYPES = {"forward", "backward", "alternate"}


def parse_sfz(path: str):
    """返回 (sections, regions)。sections 是 [(名称, {opcode: 值})]。"""
    sections: list[tuple[str, dict[str, str]]] = []
    regions: list[dict[str, str]] = []
    cur: dict[str, str] = {}
    with open(path, "r", encoding="utf-8", errors="replace") as fh:
        for raw in fh:
            line = raw.strip()
            if not line or line.startswith("//"):
                continue
            if line.startswith("<"):
                header = line.split(">")[0].lstrip("<")
                rest = line.split(">", 1)[1].strip() if ">" in line else ""
                cur = {}
                sections.append((header, cur))
                for k, v in OPCODE_RE.findall(rest):
                    cur[k] = v.strip('"')
                if header == "region":
                    regions.append(cur)
                continue
            # 注释在行尾
            if "//" in line:
                line = line.split("//", 1)[0]
            for k, v in OPCODE_RE.findall(line):
                cur[k] = v.strip('"')
    return sections, regions


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("sfz")
    ap.add_argument("--audio", action="store_true", help="解码采样做进一步校验")
    args = ap.parse_args()

    sfz_path = os.path.abspath(args.sfz)
    base = os.path.dirname(sfz_path)
    sections, regions = parse_sfz(sfz_path)
    errors: list[str] = []
    warnings: list[str] = []

    if not regions:
        print("错误：没有解析到任何 region")
        return 1

    # opcode 拼写检查
    bad_ops: dict[str, int] = defaultdict(int)
    for name, ops in sections:
        for k in ops:
            if k not in KNOWN_OPCODES:
                bad_ops[k] += 1
    if bad_ops:
        errors.append(
            "未知 opcode（播放器会静默忽略）："
            + ", ".join(f"{k}×{v}" for k, v in sorted(bad_ops.items()))
        )

    key_cov = defaultdict(int)
    vel_cov = defaultdict(int)
    missing = set()

    for i, r in enumerate(regions):
        sample = r.get("sample")
        if not sample:
            errors.append(f"region {i}: 缺少 sample=")
            continue
        full = os.path.join(base, sample)
        if not os.path.isfile(full):
            missing.add(sample)
            continue

        try:
            lo = int(r.get("lokey", 0))
            hi = int(r.get("hikey", 127))
            vlo = int(r.get("lovel", 1))
            vhi = int(r.get("hivel", 127))
        except ValueError:
            errors.append(f"region {i}: 键位/力度不是整数")
            continue
        if lo > hi:
            errors.append(f"region {i}: lokey {lo} > hikey {hi}")
        if vlo > vhi:
            errors.append(f"region {i}: lovel {vlo} > hivel {vhi}")
        for k in range(max(0, lo), min(127, hi) + 1):
            key_cov[k] += 1
        for v in range(max(1, vlo), min(127, vhi) + 1):
            vel_cov[v] += 1

        trig = r.get("trigger")
        if trig and trig not in VALID_TRIGGERS:
            errors.append(f"region {i}: trigger={trig} 非法")
        direction = r.get("direction")
        if direction and direction not in VALID_DIRECTIONS:
            errors.append(f"region {i}: direction={direction} 非法")
        loop_type = r.get("loop_type")
        if loop_type and loop_type not in VALID_LOOP_TYPES:
            errors.append(f"region {i}: loop_type={loop_type} 非法")

        lm = r.get("loop_mode")
        if lm:
            if lm not in VALID_LOOP_MODES:
                errors.append(f"region {i}: loop_mode={lm} 非法")
            elif lm in ("loop_continuous", "loop_sustain"):
                ls = int(r.get("loop_start", 0))
                le = int(r.get("loop_end", 0))
                if le <= ls:
                    errors.append(f"region {i}: loop_end {le} <= loop_start {ls}")

        sl = r.get("seq_length")
        if sl:
            sl_i = int(sl)
            sp_i = int(r.get("seq_position", 1))
            if sl_i < 1:
                errors.append(f"region {i}: seq_length={sl_i} 非法")
            if not (1 <= sp_i <= sl_i):
                errors.append(f"region {i}: seq_position {sp_i} 超出 1..{sl_i}")

        if args.audio:
            try:
                import soundfile as sf

                info = sf.info(full)
                if lm in ("loop_continuous", "loop_sustain"):
                    if int(r.get("loop_end", 0)) >= info.frames:
                        errors.append(
                            f"region {i}: loop_end 超出采样长度 {info.frames}"
                        )
                if r.get("offset"):
                    if int(r["offset"]) >= info.frames:
                        errors.append(f"region {i}: offset 超出采样长度")
            except ImportError:
                warnings.append("未安装 soundfile，跳过音频解码校验")
                args.audio = False
            except Exception as exc:  # noqa: BLE001
                errors.append(f"region {i}: 采样无法解码 {sample}: {exc}")

    if missing:
        errors.append(f"{len(missing)} 个采样文件缺失，例如：{sorted(missing)[:5]}")

    uncovered = [k for k in range(128) if key_cov[k] == 0]
    if len(uncovered) == 128:
        errors.append("没有任何键位被覆盖")
    elif uncovered:
        warnings.append(
            f"{len(uncovered)} 个键位没有 region（正常，取样音色只映射部分键）："
            f"{uncovered[:12]}{'...' if len(uncovered) > 12 else ''}"
        )
    gaps = [
        v
        for v in range(1, 128)
        if vel_cov[v] == 0 and any(
            vel_cov[x] for x in range(max(1, v - 1), min(128, v + 2))
        )
    ]
    if gaps:
        warnings.append(f"力度层有空洞：{gaps[:12]}")

    print(f"SFZ: {sfz_path}")
    print(f"段: {len(sections)}，region 数: {len(regions)}，唯一采样: {len({r.get('sample') for r in regions})}")
    print(f"键位覆盖: {sum(1 for k in range(128) if key_cov[k])}/128")
    for w in warnings:
        print(f"  警告: {w}")
    for e in errors:
        print(f"  错误: {e}")
    if errors:
        print("校验失败")
        return 1
    print("校验通过")
    return 0


if __name__ == "__main__":
    sys.exit(main())
