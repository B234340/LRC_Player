#!/usr/bin/env python3
"""Builds a portable package: one folder, zipped.

    python3 tools/package/package_portable.py                      # Windows (default)
    python3 tools/package/package_portable.py --platform macos     # macOS Apple Silicon
    python3 tools/package/package_portable.py --no-build           # package the existing build

Output: dist/LRC_Player-<version>-<platform>-portable.zip containing a single top-level folder
LRC_Player-<version>-<platform>-portable/ with the player (LRCPlayer.exe / LRCPlayer), a
README.txt for users and the lrc-align tool; on Windows also the screen saver LRCPlayer.scr. Settings, library data and logs go to the `data`
folder next to the executable (created on first start), so the folder can live anywhere (USB
stick, Desktop) and is removed by deleting it.

Platforms:
  win64        x86_64-pc-windows-gnu (cross build with MinGW-w64 from any host)
  macos-arm64  aarch64-apple-darwin (build on a Mac); the zip keeps the executable bit
"""
from __future__ import annotations

import argparse
import os
import re
import shutil
import stat
import subprocess
import sys
import zipfile
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PROFILE = "dist"

# Shared by both READMEs: what the app sends, and when.
NETWORK_JA = """■ インターネット接続
  アプリがインターネットに接続するのは、次の機能を使うときだけです（どちらも初期状態はオフ）。
  ・歌詞の自動取得（lrclib.net）：曲名・アーティスト名・アルバム名・再生時間を送信します。
  ・高画質のアルバムアートの取得（iTunes・MusicBrainz / Cover Art Archive）：
    再生中の曲のジャケットがない、または小さい（600px 未満）ときに、アルバム名とアーティスト名を送信します。
    取得した画像は data フォルダーに保存し、曲のファイルは変更しません。
  歌詞やアルバムアートの一括取得は、実行前に確認を表示します。
  設定は「設定」画面でいつでも変えられます。
  再生回数などの再生履歴は data フォルダーに保存するだけで、外部には送信しません。"""

# Shared by both READMEs: features worth knowing about that are not obvious from the UI.
FEATURES_JA = """■ 便利な機能
  ・再生ボタンを右クリック：スリープタイマー（15〜120 分後 / 曲の終わりで停止）と再生速度（0.5〜2 倍）。
  ・設定 → 再生：クロスフェード（初期状態はオフ。同じアルバムの曲はギャップレスのまま）。
  ・プレイリスト画面の「最近再生した曲」「よく聴く曲」は、再生履歴から自動で作られます。
  ・ライブラリ画面の右上の「再スキャン」で、フォルダーの変更をすぐに反映できます。
  ・曲に埋め込まれたタイミング付き歌詞も表示します（.lrc があればそちらを優先）。"""

README_WIN = """LRC Player {version}（Windows 64bit ポータブル版）
================================================

■ 使い方
  LRCPlayer.exe をダブルクリックすると起動します。インストールは不要です。

■ データの保存場所
  設定・ライブラリ・プレイリスト・再生状態などは、LRCPlayer.exe と同じフォルダーの
  「data」フォルダーに保存されます（初回起動時に作られます）。
  フォルダーごと USB メモリーや別の PC にコピーすれば、設定ごと持ち運べます。
  ※ 書き込みできない場所（Program Files など）には置かないでください。

{network}

{features}

■ スクリーンセーバー（任意）
  LRCPlayer.scr は、時計・歌詞・再生中の曲を表示するスクリーンセーバーです。
  LRCPlayer.exe と同じフォルダーに置いたまま、設定 → 外観 →「スクリーンセーバーとして使う」から設定します。
  設定した後にフォルダーを移動したときは、もう一度設定してください。

■ アップデート
  新しい版の LRCPlayer.exe と LRCPlayer.scr（と tools フォルダー）で上書きしてください。
  data フォルダーはそのまま使えます。

■ アンインストール
  フォルダーごと削除してください。アプリ自身はレジストリーなどを使いません。
  スクリーンセーバーに設定している場合は、先に Windows の設定で「(なし)」に戻してください。

■ 文字タイミングの自動生成（任意）
  tools/lrc_align は、曲の音声から文字ごとのタイミングを作る Python ツールです。
  使い方は tools/lrc_align/README.md を参照してください（Python 3.9 以上が必要）。

■ 動作環境
  Windows 10 / 11（64bit）、OpenGL 2.0 以上に対応したグラフィックス。
"""

README_MAC = """LRC Player {version}（macOS Apple Silicon ポータブル版）
================================================

■ 使い方
  LRCPlayer をダブルクリック（またはターミナルで ./LRCPlayer）すると起動します。
  インストールは不要です。
  署名していないため、ほかの Mac で初めて開くときは、Finder で右クリック →「開く」を選んでください。

■ データの保存場所
  設定・ライブラリ・プレイリスト・再生状態などは、LRCPlayer と同じフォルダーの
  「data」フォルダーに保存されます（初回起動時に作られます）。
  フォルダーごとコピーすれば、設定ごと持ち運べます。書き込みできる場所に置いてください。

{network}

{features}

■ 音質の設定（macOS）
  設定 →「音質」で、出力デバイスのサンプルレートを曲に合わせる（リサンプリングなし）、
  デバイスのビット深度を上げる、のオプションを選べます（どちらも既定はオフ、終了時に元へ戻します）。

■ アップデート
  新しい版の LRCPlayer（と tools フォルダー）で上書きしてください。
  data フォルダーはそのまま使えます。

■ アンインストール
  フォルダーごと削除してください。

■ 文字タイミングの自動生成（任意）
  tools/lrc_align は、曲の音声から文字ごとのタイミングを作る Python ツールです。
  使い方は tools/lrc_align/README.md を参照してください（Python 3.9 以上が必要）。

■ 動作環境
  macOS（Apple Silicon）。
"""


@dataclass(frozen=True)
class Platform:
    name: str
    target: str
    built: str  # file name cargo produces
    exe: str  # file name in the package
    readme: str
    crlf: bool  # README line endings / BOM for Notepad
    # Further programs: (package, file name cargo produces, file name in the package).
    extra: tuple[tuple[str, str, str], ...] = ()


PLATFORMS = {
    "win64": Platform("win64", "x86_64-pc-windows-gnu", "lrc_player_gui.exe", "LRCPlayer.exe", README_WIN, True,
                      (("lrc_player_saver", "lrc_player_saver.exe", "LRCPlayer.scr"),)),
    "macos-arm64": Platform("macos-arm64", "aarch64-apple-darwin", "lrc_player_gui", "LRCPlayer", README_MAC, False),
}
ALIASES = {"windows": "win64", "macos": "macos-arm64", "mac": "macos-arm64"}


def version() -> str:
    text = (ROOT / "apps/gui/Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'^version\s*=\s*"([^"]+)"', text, re.M)
    if not m:
        sys.exit("version not found in apps/gui/Cargo.toml")
    return m.group(1)


def build(platform: Platform) -> None:
    cmd = ["cargo", "build", "--profile", PROFILE, "-p", "lrc_player_gui", "--target", platform.target]
    for package, _, _ in platform.extra:
        cmd += ["-p", package]
    print("+", " ".join(cmd), flush=True)
    subprocess.run(cmd, cwd=ROOT, check=True)


def copy_tool(dst: Path) -> None:
    src = ROOT / "tools/lrc_align"
    ignore = shutil.ignore_patterns("__pycache__", "*.pyc", "*.egg-info", "tests", ".pytest_cache", ".DS_Store")
    shutil.copytree(src, dst, ignore=ignore)


def write_readme(path: Path, platform: Platform, ver: str) -> None:
    text = platform.readme.format(version=ver, network=NETWORK_JA, features=FEATURES_JA)
    if platform.crlf:
        path.write_text(text.replace("\n", "\r\n"), encoding="utf-8-sig")
    else:
        path.write_text(text, encoding="utf-8")


def write_zip(archive: Path, stage: Path, base: Path) -> None:
    """Zips `stage` with paths relative to `base`, keeping Unix permissions (the macOS
    executable must stay executable after unzipping)."""
    with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        for path in sorted(stage.rglob("*")):
            if not path.is_file() or path.name == ".DS_Store":
                continue
            info = zipfile.ZipInfo.from_file(path, path.relative_to(base).as_posix())
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = (stat.S_IMODE(path.stat().st_mode) | stat.S_IFREG) << 16
            with open(path, "rb") as f:
                z.writestr(info, f.read(), compresslevel=9)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--platform", default="win64", help="win64 (default) or macos-arm64 (also: windows, macos)")
    ap.add_argument("--no-build", action="store_true", help="package the existing dist build")
    args = ap.parse_args()
    key = ALIASES.get(args.platform, args.platform)
    if key not in PLATFORMS:
        sys.exit(f"unknown platform {args.platform!r}; use one of {', '.join(PLATFORMS)}")
    platform = PLATFORMS[key]

    ver = version()
    if not args.no_build:
        build(platform)
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
    built = target_dir / platform.target / PROFILE
    programs = [(built / platform.built, platform.exe)] + [(built / src, dst) for _, src, dst in platform.extra]
    for exe, _ in programs:
        if not exe.is_file():
            sys.exit(f"missing {exe} (run without --no-build)")

    name = f"LRC_Player-{ver}-{platform.name}-portable"
    dist = ROOT / "dist"
    stage = dist / name
    if stage.exists():
        shutil.rmtree(stage)
    stage.mkdir(parents=True)
    for exe, dst in programs:
        shutil.copy2(exe, stage / dst)
        (stage / dst).chmod(0o755)
    write_readme(stage / "README.txt", platform, ver)
    copy_tool(stage / "tools" / "lrc_align")

    archive = dist / f"{name}.zip"
    if archive.exists():
        archive.unlink()
    write_zip(archive, stage, dist)
    size = archive.stat().st_size / 1e6
    print(f"wrote {archive.relative_to(ROOT)} ({size:.1f} MB)")


if __name__ == "__main__":
    main()
