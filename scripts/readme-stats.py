#!/usr/bin/env python3
"""生成 README 使用的贡献者图与 Star 历史图（assets/*.svg）。

由 .github/workflows/readme-stats.yml 定时运行，只依赖 Python 标准库。
本地预览：

    GITHUB_TOKEN=$(gh auth token) python3 scripts/readme-stats.py
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import json
import math
import os
import sys
import time
import urllib.error
import urllib.request
from xml.sax.saxutils import escape

API = "https://api.github.com"
UA = "mi-band-emulator-readme-stats"
FONT = (
    "-apple-system,BlinkMacSystemFont,'Segoe UI','Noto Sans',"
    "'PingFang SC','Microsoft YaHei',sans-serif"
)

# 图表宽度保持一致，README 中纵向排列时左右对齐。
CHART_W = 768

MAX_TILES = 28
TILE_W = 96
TILE_GAP = 10
TILE_H = 104
TILE_ROW_GAP = 8
PAD = 18
HEADER_H = 38

MAX_STAR_PAGES = 50


def request(url: str, token: str | None = None, accept: str = "application/vnd.github+json", raw: bool = False, retries: int = 3):
    headers = {"User-Agent": UA, "Accept": accept}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if url.startswith(API):
        headers["X-GitHub-Api-Version"] = "2022-11-28"
    last_error: Exception | None = None
    for attempt in range(retries):
        try:
            req = urllib.request.Request(url, headers=headers)
            with urllib.request.urlopen(req, timeout=30) as resp:
                body = resp.read()
            return body if raw else json.loads(body.decode("utf-8"))
        except urllib.error.HTTPError as exc:
            last_error = exc
            if exc.code not in (429, 500, 502, 503, 504):
                raise
            retry_after = exc.headers.get("Retry-After")
            delay = float(retry_after) if retry_after and retry_after.isdigit() else 2.0 * (attempt + 1)
        except (urllib.error.URLError, TimeoutError, ConnectionError) as exc:
            last_error = exc
            delay = 2.0 * (attempt + 1)
        if attempt + 1 < retries:
            time.sleep(min(delay, 30.0))
    assert last_error is not None
    raise last_error


def fetch_repo(repo: str, token: str | None) -> dict:
    return request(f"{API}/repos/{repo}", token)


def fetch_star_dates(repo: str, token: str | None, total: int) -> tuple[list[dt.date], bool]:
    """返回按时间升序的 Star 日期（UTC），第二项表示是否因页数上限被截断。"""
    pages = min(MAX_STAR_PAGES, max(1, math.ceil(total / 100)))
    dates: list[dt.date] = []
    truncated = False
    for page in range(1, pages + 1):
        items = request(
            f"{API}/repos/{repo}/stargazers?per_page=100&page={page}",
            token,
            accept="application/vnd.github.star+json",
        )
        for item in items:
            stamp = item.get("starred_at")
            if not stamp:
                continue
            dates.append(dt.datetime.strptime(stamp, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=dt.timezone.utc).date())
        if len(items) < 100:
            break
        if page == pages and total > MAX_STAR_PAGES * 100:
            truncated = True
    dates.sort()
    return dates, truncated


def fetch_contributors(repo: str, token: str | None) -> list[dict]:
    return request(f"{API}/repos/{repo}/contributors?per_page=100&anon=0", token) or []


def fetch_avatar(url: str) -> tuple[str, str] | None:
    """下载 96px 头像并内嵌为 data URI，避免 SVG 引用外部资源失效。"""
    sized = f"{url}{'&' if '?' in url else '?'}s=96"
    try:
        data = request(sized, None, accept="image/png,image/jpeg,image/*", raw=True, retries=2)
    except Exception as exc:  # 头像失败不应阻塞整张图
        print(f"warning: 头像下载失败 {url}: {exc}", file=sys.stderr)
        return None
    if data.startswith(b"\x89PNG"):
        mime = "image/png"
    elif data.startswith(b"\xff\xd8\xff"):
        mime = "image/jpeg"
    elif data[:4] == b"RIFF" and data[8:12] == b"WEBP":
        mime = "image/webp"
    else:
        print(f"warning: 无法识别的头像格式 {url}", file=sys.stderr)
        return None
    return mime, base64.b64encode(data).decode("ascii")


def style_block(light: dict[str, str], dark: dict[str, str]) -> str:
    light_css = "\n".join(f"      {selector} {{ {declaration}; }}" for selector, declaration in light.items())
    dark_css = "\n".join(f"        {selector} {{ {declaration}; }}" for selector, declaration in dark.items())
    return (
        "    <style>\n"
        f"      .t {{ font-family: {FONT}; }}\n"
        f"{light_css}\n"
        "      @media (prefers-color-scheme: dark) {\n"
        f"{dark_css}\n"
        "      }\n"
        "    </style>\n"
    )


def star_theme() -> tuple[dict[str, str], dict[str, str]]:
    light = {
        ".bg": "fill: transparent",
        ".title": f"fill: #1f2328; font-family: {FONT}; font-size: 15px; font-weight: 600",
        ".muted": f"fill: #656d76; font-family: {FONT}; font-size: 11px",
        ".axis-label": f"fill: #656d76; font-family: {FONT}; font-size: 10.5px",
        ".grid": "stroke: #d8dee4; stroke-width: 1; stroke-dasharray: 3 4",
        ".axis": "stroke: #d0d7de; stroke-width: 1",
        ".line": "fill: none; stroke: #0969da; stroke-width: 2; stroke-linejoin: round; stroke-linecap: round",
        ".area-from": "stop-color: #0969da; stop-opacity: 0.26",
        ".area-to": "stop-color: #0969da; stop-opacity: 0",
        ".dot": "fill: #0969da",
        ".total": f"fill: #0969da; font-family: {FONT}; font-size: 12px; font-weight: 600",
        ".empty": f"fill: #8b949e; font-family: {FONT}; font-size: 13px",
    }
    dark = {
        ".title": "fill: #e6edf3",
        ".muted": "fill: #8b949e",
        ".axis-label": "fill: #8b949e",
        ".grid": "stroke: #21262d",
        ".axis": "stroke: #30363d",
        ".line": "stroke: #58a6ff",
        ".area-from": "stop-color: #58a6ff; stop-opacity: 0.28",
        ".area-to": "stop-color: #58a6ff; stop-opacity: 0",
        ".dot": "fill: #58a6ff",
        ".total": "fill: #58a6ff",
        ".empty": "fill: #6e7681",
    }
    return light, dark


def nice_step(raw: float) -> float:
    if raw <= 1:
        return 1
    exponent = math.floor(math.log10(raw))
    base = 10.0 ** exponent
    for multiple in (1, 2, 2.5, 5, 10):
        if raw <= multiple * base:
            return multiple * base
    return 10 * base


def build_star_svg(dates: list[dt.date], total: int, today: dt.date, truncated: bool = False) -> str:
    w, h = CHART_W, 336
    left, right, top, bottom = 56, 24, 56, 46
    plot_w, plot_h = w - left - right, h - top - bottom

    def x_of(day: dt.date) -> float:
        span = (end - start).days or 1
        return left + (day - start).days / span * plot_w

    if total <= 0:
        end = today
        start = today - dt.timedelta(days=29)
    else:
        first = dates[0] if dates else today
        last = dates[-1] if dates else today
        start = first
        end = today if today > last else last
        if (end - start).days < 7:
            start = end - dt.timedelta(days=7)

    ymax_raw = max(total * 1.15, 4.0)
    step = nice_step(ymax_raw / 4)
    ymax = step * math.ceil(ymax_raw / step)

    def y_of(value: float) -> float:
        return top + plot_h - (value / ymax) * plot_h

    # 按天累计，同一天的多次 Star 合并为一次跳变。
    counts: dict[dt.date, int] = {}
    for day in dates:
        counts[day] = counts.get(day, 0) + 1
    running = 0
    points: list[tuple[dt.date, int]] = []
    for day in sorted(counts):
        running += counts[day]
        points.append((day, running))

    parts: list[str] = []
    parts.append(
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" '
        f'role="img" aria-labelledby="star-title star-desc">'
    )
    parts.append('  <title id="star-title">Star 历史</title>')
    parts.append(
        f'  <desc id="star-desc">仓库累计 Star 数量走势，当前共 {total} 个 Star，更新于 {today.isoformat()}。</desc>'
    )
    light, dark = star_theme()
    parts.append(style_block(light, dark))
    parts.append(f'  <defs><linearGradient id="star-area" x1="0" y1="0" x2="0" y2="1">'
                 f'<stop offset="0%" class="area-from"/><stop offset="100%" class="area-to"/>'
                 f'</linearGradient></defs>')
    parts.append(f'  <rect class="bg" width="{w}" height="{h}"/>')
    parts.append(f'  <text class="t title" x="{left}" y="30">Star 历史</text>')
    total_label = f"{total} Star" + ("（仅统计最近 5000 个）" if truncated else "")
    parts.append(f'  <text class="t total" x="{w - right}" y="30" text-anchor="end">{escape(total_label)}</text>')
    parts.append(f'  <text class="t muted" x="{w - right}" y="{h - 10}" text-anchor="end">更新于 {today.isoformat()}</text>')

    # 横向网格与 Y 轴刻度
    base_y = y_of(0)
    ticks: list[float] = []
    if total <= 0 or not points:
        ticks = [0.0]
    else:
        tick = 0.0
        while tick <= ymax + 1e-6:
            ticks.append(tick)
            tick += step
    for value in ticks:
        y = y_of(value)
        cls = "axis" if value == 0 else "grid"
        parts.append(f'  <line class="{cls}" x1="{left}" y1="{y:.1f}" x2="{w - right}" y2="{y:.1f}"/>')
        label = f"{value:g}"
        parts.append(f'  <text class="t axis-label" x="{left - 10}" y="{y + 3.5:.1f}" text-anchor="end">{label}</text>')

    # X 轴日期刻度
    span_days = (end - start).days or 1
    fmt = "%Y-%m-%d" if span_days <= 400 else "%Y-%m"
    ticks = 5
    for i in range(ticks):
        day = start + dt.timedelta(days=round(i * span_days / (ticks - 1)))
        x = x_of(day)
        anchor = "start" if i == 0 else "end" if i == ticks - 1 else "middle"
        parts.append(
            f'  <text class="t axis-label" x="{x:.1f}" y="{h - bottom + 18}" text-anchor="{anchor}">{day.strftime(fmt)}</text>'
        )

    if total <= 0 or not points:
        parts.append(
            f'  <text class="t empty" x="{left + plot_w / 2:.1f}" y="{top + plot_h / 2:.1f}" '
            f'text-anchor="middle">尚无 Star，等待第一颗星标</text>'
        )
    else:
        x_start = x_of(start)
        x_end = x_of(end)
        line = f"M {x_start:.1f} {base_y:.1f}"
        prev_y = base_y
        for day, cum in points:
            x = x_of(day)
            y = y_of(cum)
            line += f" H {x:.1f} V {y:.1f}"
            prev_y = y
        line += f" H {x_end:.1f}"
        area = f"{line} V {base_y:.1f} H {x_start:.1f} Z"
        parts.append(f'  <path class="area" d="{area}" fill="url(#star-area)"/>')
        parts.append(f'  <path class="line" d="{line}"/>')
        last_day, last_cum = points[-1]
        parts.append(f'  <circle class="dot" cx="{x_of(last_day):.1f}" cy="{y_of(last_cum):.1f}" r="3.5"/>')

    parts.append("</svg>")
    return "\n".join(parts) + "\n"


def contributor_theme() -> tuple[dict[str, str], dict[str, str]]:
    light = {
        ".bg": "fill: transparent",
        ".title": f"fill: #1f2328; font-family: {FONT}; font-size: 15px; font-weight: 600",
        ".count": f"fill: #656d76; font-family: {FONT}; font-size: 11px",
        ".login": f"fill: #1f2328; font-family: {FONT}; font-size: 12px; font-weight: 600",
        ".ring": "fill: none; stroke: #d0d7de; stroke-width: 1.5",
        ".fallback": "fill: #ddf4ff",
        ".fallback-text": f"fill: #0969da; font-family: {FONT}; font-size: 22px; font-weight: 600",
    }
    dark = {
        ".title": "fill: #e6edf3",
        ".count": "fill: #8b949e",
        ".login": "fill: #e6edf3",
        ".ring": "stroke: #30363d",
        ".fallback": "fill: #1c2d41",
        ".fallback-text": "fill: #58a6ff",
    }
    return light, dark


def short_login(login: str, limit: int = 13) -> str:
    return login if len(login) <= limit else login[: limit - 1] + "…"


def build_contributors_svg(contributors: list[dict], avatars: dict[str, tuple[str, str] | None]) -> str:
    entries = contributors[:MAX_TILES]
    overflow = len(contributors) - len(entries)
    if overflow > 0:
        entries = entries[: MAX_TILES - 1]

    tiles = len(entries) + (1 if overflow > 0 else 0)
    cols = max(1, min(tiles, 7))
    rows = max(1, math.ceil(tiles / cols))
    w = PAD * 2 + cols * TILE_W + (cols - 1) * TILE_GAP
    tiles_top = HEADER_H
    h = tiles_top + rows * TILE_H + (rows - 1) * TILE_ROW_GAP + PAD

    total = len(contributors)
    parts: list[str] = []
    parts.append(
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" '
        f'role="img" aria-labelledby="contrib-title contrib-desc">'
    )
    parts.append('  <title id="contrib-title">贡献者</title>')
    parts.append(f'  <desc id="contrib-desc">仓库贡献者头像与提交次数，共 {total} 人。</desc>')
    light, dark = contributor_theme()
    parts.append(style_block(light, dark))
    parts.append(f'  <rect class="bg" width="{w}" height="{h}"/>')
    parts.append(f'  <text class="t title" x="{PAD}" y="24">贡献者</text>')
    parts.append(f'  <text class="t count" x="{w - PAD}" y="24" text-anchor="end">{total} 人</text>')

    defs: list[str] = []
    for index, item in enumerate(entries):
        col, row = index % cols, index // cols
        tx = PAD + col * (TILE_W + TILE_GAP)
        ty = tiles_top + row * (TILE_H + TILE_ROW_GAP)
        cx = tx + TILE_W / 2
        cy = ty + 34
        login = str(item.get("login", "anonymous"))
        count = int(item.get("contributions", 0) or 0)
        avatar = avatars.get(login)
        if avatar:
            mime, b64 = avatar
            defs.append(
                f'    <clipPath id="avatar-{index}"><circle cx="{cx:.1f}" cy="{cy:.1f}" r="28"/></clipPath>'
            )
            parts.append(
                f'  <image x="{cx - 28:.1f}" y="{cy - 28:.1f}" width="56" height="56" '
                f'preserveAspectRatio="xMidYMid slice" clip-path="url(#avatar-{index})" '
                f'href="data:{mime};base64,{b64}"/>'
            )
        else:
            parts.append(f'  <circle class="fallback" cx="{cx:.1f}" cy="{cy:.1f}" r="28"/>')
            letter = escape(login[:1].upper() or "?")
            parts.append(
                f'  <text class="t fallback-text" x="{cx:.1f}" y="{cy + 8:.1f}" text-anchor="middle">{letter}</text>'
            )
        parts.append(f'  <circle class="ring" cx="{cx:.1f}" cy="{cy:.1f}" r="28"/>')
        parts.append(
            f'  <text class="t login" x="{cx:.1f}" y="{ty + 82:.1f}" text-anchor="middle">{escape(short_login(login))}</text>'
        )
        parts.append(
            f'  <text class="t count" x="{cx:.1f}" y="{ty + 98:.1f}" text-anchor="middle">{count} 次提交</text>'
        )

    if overflow > 0:
        index = len(entries)
        col, row = index % cols, index // cols
        tx = PAD + col * (TILE_W + TILE_GAP)
        ty = tiles_top + row * (TILE_H + TILE_ROW_GAP)
        cx = tx + TILE_W / 2
        cy = ty + 34
        parts.append(f'  <circle class="fallback" cx="{cx:.1f}" cy="{cy:.1f}" r="28"/>')
        parts.append(
            f'  <text class="t fallback-text" x="{cx:.1f}" y="{cy + 8:.1f}" text-anchor="middle">+{overflow}</text>'
        )
        parts.append(f'  <circle class="ring" cx="{cx:.1f}" cy="{cy:.1f}" r="28"/>')
        parts.append(
            f'  <text class="t count" x="{cx:.1f}" y="{ty + 90:.1f}" text-anchor="middle">更多贡献者</text>'
        )

    if defs:
        parts.insert(4, "  <defs>\n" + "\n".join(defs) + "\n  </defs>")
    parts.append("</svg>")
    return "\n".join(parts) + "\n"


def write_if_changed(path: str, content: str) -> bool:
    if os.path.exists(path):
        with open(path, "r", encoding="utf-8", newline="") as handle:
            if handle.read() == content:
                print(f"unchanged: {path}")
                return False
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8", newline="\n") as handle:
        handle.write(content)
    os.replace(tmp, path)
    print(f"updated: {path}")
    return True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", ""), help="owner/name")
    parser.add_argument("--out", default="assets", help="输出目录")
    args = parser.parse_args()
    if "/" not in args.repo:
        parser.error("需要 --repo owner/name 或环境变量 GITHUB_REPOSITORY")
    token = os.environ.get("GITHUB_TOKEN") or None
    today = dt.datetime.now(dt.timezone.utc).date()

    repo_info = fetch_repo(args.repo, token)
    total_stars = int(repo_info.get("stargazers_count", 0) or 0)

    star_dates, truncated = fetch_star_dates(args.repo, token, total_stars)
    star_svg = build_star_svg(star_dates, max(total_stars, len(star_dates)), today, truncated)
    write_if_changed(os.path.join(args.out, "star-history.svg"), star_svg)

    contributors = fetch_contributors(args.repo, token)
    contributors.sort(key=lambda item: (-int(item.get("contributions", 0) or 0), str(item.get("login", ""))))
    avatars: dict[str, tuple[str, str] | None] = {}
    for item in contributors[:MAX_TILES]:
        login = str(item.get("login", "anonymous"))
        url = item.get("avatar_url")
        avatars[login] = fetch_avatar(url) if url else None
    contrib_svg = build_contributors_svg(contributors, avatars)
    write_if_changed(os.path.join(args.out, "contributors.svg"), contrib_svg)
    return 0


if __name__ == "__main__":
    sys.exit(main())
