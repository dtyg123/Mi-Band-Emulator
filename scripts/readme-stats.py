#!/usr/bin/env python3
"""生成 README 使用的贡献者图与 Star 星图（assets/*.svg）。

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
import re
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

# 7 列 × 14 行刚好排满，取 98 位让最后一行不留缺口。
MAX_CONTRIBUTORS = 98
TILE_W = 96
TILE_GAP = 10
TILE_H = 104
TILE_ROW_GAP = 8
PAD = 18
# 贡献者图底部“共 N 位贡献者”文字占用的高度。
FOOTER_H = 38

MAX_STAR_PAGES = 50


def request(
    url: str,
    token: str | None = None,
    accept: str = "application/vnd.github+json",
    raw: bool = False,
    retries: int = 3,
    with_headers: bool = False,
):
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
                response_headers = resp.headers
            payload = body if raw else json.loads(body.decode("utf-8"))
            return (payload, response_headers) if with_headers else payload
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
    """按 GitHub 默认排序（提交次数从多到少）返回前 98 位贡献者。"""
    return request(f"{API}/repos/{repo}/contributors?per_page={MAX_CONTRIBUTORS}&anon=0", token) or []


def fetch_contributor_total(repo: str, token: str | None) -> int:
    """通过分页头统计贡献者总数，不受只展示前 98 位的限制。"""
    payload, headers = request(f"{API}/repos/{repo}/contributors?per_page=1&anon=0", token, with_headers=True)
    items = payload or []
    if not items:
        return 0
    link = headers.get("Link", "") if headers else ""
    match = re.search(r'[?&]page=(\d+)>[^<]*;\s*rel="last"', link)
    if match:
        return int(match.group(1))
    return len(items)


def fetch_commit_counts(repo: str, token: str | None) -> tuple[dict[str, int], bool]:
    """直接分页统计默认分支各作者的提交数。

    GitHub 的 contributors 接口返回的 contributions 有缓存延迟（实测 22 次只报 14），
    因此改为自己遍历 commits 列表，按 author.login 计数；最多翻 100 页（1 万条提交）。
    """
    counts: dict[str, int] = {}
    max_pages = 100
    for page in range(1, max_pages + 1):
        items = request(f"{API}/repos/{repo}/commits?per_page=100&page={page}", token) or []
        for item in items:
            author = item.get("author") or {}
            committer = item.get("committer") or {}
            login = author.get("login") or committer.get("login")
            if login:
                counts[login] = counts.get(login, 0) + 1
        if len(items) < 100:
            return counts, False
    return counts, True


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


def pchip_slopes(xs: list[float], ys: list[float]) -> list[float]:
    """Fritsch-Carlson 单调三次 Hermite 斜率，保证平滑曲线只升不降。"""
    n = len(xs)
    if n < 2:
        return [0.0] * n
    h = [xs[i + 1] - xs[i] for i in range(n - 1)]
    delta = [(ys[i + 1] - ys[i]) / h[i] if h[i] else 0.0 for i in range(n - 1)]
    if n == 2:
        return [delta[0], delta[0]]
    m = [0.0] * n
    for i in range(1, n - 1):
        if delta[i - 1] * delta[i] <= 0:
            m[i] = 0.0
        else:
            w1 = 2 * h[i] + h[i - 1]
            w2 = h[i] + 2 * h[i - 1]
            m[i] = (w1 + w2) / (w1 / delta[i - 1] + w2 / delta[i])

    def endpoint(h0: float, h1: float, d0: float, d1: float) -> float:
        value = ((2 * h0 + h1) * d0 - h0 * d1) / (h0 + h1)
        if value * d0 <= 0:
            return 0.0
        if d0 * d1 <= 0 and abs(value) > 3 * abs(d0):
            return 3 * d0
        return value

    m[0] = endpoint(h[0], h[1], delta[0], delta[1])
    m[-1] = endpoint(h[-1], h[-2], delta[-1], delta[-2])
    return m


def smooth_curve(points: list[tuple[float, float]]) -> str:
    """把点列转成平滑的 SVG 三次贝塞尔路径。"""
    xs = [p[0] for p in points]
    ys = [p[1] for p in points]
    slopes = pchip_slopes(xs, ys)
    parts = [f"M {xs[0]:.2f} {ys[0]:.2f}"]
    for i in range(len(points) - 1):
        h = xs[i + 1] - xs[i]
        parts.append(
            f"C {xs[i] + h / 3:.2f} {ys[i] + slopes[i] * h / 3:.2f} "
            f"{xs[i + 1] - h / 3:.2f} {ys[i + 1] - slopes[i + 1] * h / 3:.2f} "
            f"{xs[i + 1]:.2f} {ys[i + 1]:.2f}"
        )
    return " ".join(parts)


def date_ticks(start: dt.date, end: dt.date) -> list[tuple[dt.date, str]]:
    """按时间跨度自动选择日期刻度：跨度越长，相邻刻度间隔越大。"""
    span = (end - start).days
    if span <= 0:
        return [(start, start.strftime("%Y-%m-%d"))]
    if span < 60:
        step_days = next(s for s in (1, 2, 3, 5, 7, 14) if span / s <= 7)
        fmt = "%m-%d" if start.year == end.year else "%Y-%m-%d"
        ticks: list[tuple[dt.date, str]] = []
        offset = 0
        while offset <= span:
            day = start + dt.timedelta(days=offset)
            ticks.append((day, day.strftime(fmt)))
            offset += step_days
        return ticks

    step_months = next(s for s in (1, 2, 3, 6, 12, 24, 60, 120) if span / (s * 30.44) <= 7)
    fmt = "%Y" if step_months >= 12 else "%Y-%m"
    base = start.year * 12 + (start.month - 1)
    ticks = []
    cursor = dt.date(start.year, start.month, 1)
    while cursor <= end:
        index = cursor.year * 12 + (cursor.month - 1) - base
        if index % step_months == 0 and cursor >= start:
            ticks.append((cursor, cursor.strftime(fmt)))
        cursor = dt.date(cursor.year + cursor.month // 12, cursor.month % 12 + 1, 1)
    if len(ticks) < 2:
        # 跨度较短且错过月份对齐点时，按天均分 5 个刻度
        step_days = max(1, round(span / 4))
        ticks = []
        for i in range(5):
            day = min(start + dt.timedelta(days=i * step_days), end)
            ticks.append((day, day.strftime("%Y-%m-%d")))
    return ticks


def build_star_svg(
    dates: list[dt.date],
    total: int,
    today: dt.date,
    created: dt.date | None = None,
    truncated: bool = False,
) -> str:
    w, h = CHART_W, 336
    left, right, top, bottom = 56, 24, 56, 46
    plot_w, plot_h = w - left - right, h - top - bottom

    # 横轴从建仓日算起；仓库当天新建时用 1 天的最小跨度避免零宽。
    start = created or (dates[0] if dates else today)
    if start > today:
        start = today
    end = max(today, dates[-1]) if dates else today
    span = max((end - start).days, 1)

    def x_of(offset_days: float) -> float:
        return left + offset_days / span * plot_w

    ymax_raw = max(total * 1.15, 4.0)
    step = nice_step(ymax_raw / 4)
    ymax = step * math.ceil(ymax_raw / step)

    def y_of(value: float) -> float:
        return top + plot_h - (value / ymax) * plot_h

    # 按天累计，同一天的多次 Star 合并为一个数据点。
    counts: dict[dt.date, int] = {}
    for day in dates:
        counts[day] = counts.get(day, 0) + 1
    running = 0
    points: list[tuple[float, float]] = []
    for day in sorted(counts):
        running += counts[day]
        points.append((float(max((day - start).days, 0)), float(running)))
    has_data = total > 0 and bool(points)
    if has_data:
        if points[0][0] > 0:
            points.insert(0, (0.0, 0.0))
        if points[-1][0] < span:
            points.append((float(span), points[-1][1]))
        if len(points) == 1:
            points.append((float(span), points[0][1]))

    parts: list[str] = []
    parts.append(
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" '
        f'role="img" aria-labelledby="star-title star-desc">'
    )
    parts.append('  <title id="star-title">Star 星图</title>')
    parts.append(
        f'  <desc id="star-desc">自 {start.isoformat()} 建仓以来的累计 Star 走势，'
        f'当前共 {total} 个 Star，更新于 {today.isoformat()}。</desc>'
    )
    light, dark = star_theme()
    parts.append(style_block(light, dark))
    parts.append(f'  <defs><linearGradient id="star-area" x1="0" y1="0" x2="0" y2="1">'
                 f'<stop offset="0%" class="area-from"/><stop offset="100%" class="area-to"/>'
                 f'</linearGradient></defs>')
    parts.append(f'  <rect class="bg" width="{w}" height="{h}"/>')
    total_label = f"{total} Star" + ("（仅统计最近 5000 个）" if truncated else "")
    parts.append(f'  <text class="t total" x="{w - right}" y="30" text-anchor="end">{escape(total_label)}</text>')
    parts.append(f'  <text class="t muted" x="{w - right}" y="{h - 10}" text-anchor="end">更新于 {today.isoformat()}</text>')

    # 横向网格与 Y 轴刻度
    base_y = y_of(0)
    value_ticks: list[float] = []
    if not has_data:
        value_ticks = [0.0]
    else:
        tick = 0.0
        while tick <= ymax + 1e-6:
            value_ticks.append(tick)
            tick += step
    for value in value_ticks:
        y = y_of(value)
        cls = "axis" if value == 0 else "grid"
        parts.append(f'  <line class="{cls}" x1="{left}" y1="{y:.1f}" x2="{w - right}" y2="{y:.1f}"/>')
        parts.append(
            f'  <text class="t axis-label" x="{left - 10}" y="{y + 3.5:.1f}" text-anchor="end">{value:g}</text>'
        )

    # X 轴日期刻度：间隔随建仓至今的跨度自动放宽
    for day, label in date_ticks(start, end):
        x = x_of(float((day - start).days))
        if x < left + 16:
            anchor = "start"
        elif x > w - right - 16:
            anchor = "end"
        else:
            anchor = "middle"
        parts.append(
            f'  <text class="t axis-label" x="{x:.1f}" y="{h - bottom + 18}" text-anchor="{anchor}">{label}</text>'
        )

    if not has_data:
        parts.append(
            f'  <text class="t empty" x="{left + plot_w / 2:.1f}" y="{top + plot_h / 2:.1f}" '
            f'text-anchor="middle">尚无 Star，等待第一颗星标</text>'
        )
    else:
        pixel_points = [(x_of(offset), y_of(value)) for offset, value in points]
        curve = smooth_curve(pixel_points)
        x_left, x_right = x_of(0.0), x_of(float(span))
        area = f"{curve} L {x_right:.2f} {base_y:.2f} L {x_left:.2f} {base_y:.2f} Z"
        parts.append(f'  <path class="area" d="{area}" fill="url(#star-area)"/>')
        parts.append(f'  <path class="line" d="{curve}"/>')
        last_x, last_y = pixel_points[-1]
        parts.append(f'  <circle class="dot" cx="{last_x:.2f}" cy="{last_y:.2f}" r="3.5"/>')

    parts.append("</svg>")
    return "\n".join(parts) + "\n"


def contributor_theme() -> tuple[dict[str, str], dict[str, str]]:
    light = {
        ".bg": "fill: transparent",
        ".count": f"fill: #656d76; font-family: {FONT}; font-size: 11px",
        ".login": f"fill: #1f2328; font-family: {FONT}; font-size: 12px; font-weight: 600",
        ".ring": "fill: none; stroke: #d0d7de; stroke-width: 1.5",
        ".fallback": "fill: #ddf4ff",
        ".fallback-text": f"fill: #0969da; font-family: {FONT}; font-size: 22px; font-weight: 600",
    }
    dark = {
        ".count": "fill: #8b949e",
        ".login": "fill: #e6edf3",
        ".ring": "stroke: #30363d",
        ".fallback": "fill: #1c2d41",
        ".fallback-text": "fill: #58a6ff",
    }
    return light, dark


def short_login(login: str, limit: int = 13) -> str:
    return login if len(login) <= limit else login[: limit - 1] + "…"


def build_contributors_svg(
    contributors: list[dict],
    avatars: dict[str, tuple[str, str] | None],
    total: int | None = None,
) -> str:
    entries = contributors[:MAX_CONTRIBUTORS]
    total = len(contributors) if total is None else max(total, len(contributors))
    tiles = len(entries)
    cols = max(1, min(tiles, 7))
    rows = max(1, math.ceil(tiles / cols))
    w = CHART_W
    top_pad = 12
    h = top_pad + rows * TILE_H + (rows - 1) * TILE_ROW_GAP + FOOTER_H

    parts: list[str] = []
    parts.append(
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" '
        f'role="img" aria-labelledby="contrib-title contrib-desc">'
    )
    parts.append('  <title id="contrib-title">贡献者</title>')
    desc = f"仓库贡献者头像与提交次数，共 {total} 人，按提交次数排列"
    desc += f"，仅显示前 {MAX_CONTRIBUTORS} 位。" if total > len(entries) else "。"
    parts.append(f'  <desc id="contrib-desc">{desc}</desc>')
    light, dark = contributor_theme()
    parts.append(style_block(light, dark))
    parts.append(f'  <rect class="bg" width="{w}" height="{h}"/>')

    def tile_origin(index: int) -> tuple[float, float]:
        row, col = divmod(index, cols)
        row_start = row * cols
        row_count = min(cols, tiles - row_start)
        row_width = row_count * TILE_W + (row_count - 1) * TILE_GAP
        row_left = (w - row_width) / 2
        tx = row_left + col * (TILE_W + TILE_GAP)
        ty = top_pad + row * (TILE_H + TILE_ROW_GAP)
        return tx, ty

    defs: list[str] = []
    for index, item in enumerate(entries):
        tx, ty = tile_origin(index)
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

    footer = f"共 {total} 位贡献者"
    if total > len(entries):
        footer += f"，仅显示前 {MAX_CONTRIBUTORS} 位"
    parts.append(f'  <text class="t count" x="{w / 2:.1f}" y="{h - 12}" text-anchor="middle">{footer}</text>')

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
    created_raw = str(repo_info.get("created_at", "") or "")
    created = None
    if created_raw:
        created = dt.datetime.strptime(created_raw, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=dt.timezone.utc).date()

    star_dates, truncated = fetch_star_dates(args.repo, token, total_stars)
    star_svg = build_star_svg(star_dates, max(total_stars, len(star_dates)), today, created, truncated)
    write_if_changed(os.path.join(args.out, "star-history.svg"), star_svg)

    # 保持 GitHub 默认顺序（按提交次数从多到少），不再本地重排。
    contributors = fetch_contributors(args.repo, token)
    total_contributors = max(fetch_contributor_total(args.repo, token), len(contributors))
    commit_counts, counts_truncated = fetch_commit_counts(args.repo, token)
    for item in contributors:
        login = str(item.get("login", "anonymous"))
        api_count = int(item.get("contributions", 0) or 0)
        actual = commit_counts.get(login)
        if actual is None:
            actual = api_count
        elif counts_truncated:
            actual = max(actual, api_count)
        item["contributions"] = actual
    avatars: dict[str, tuple[str, str] | None] = {}
    for item in contributors[:MAX_CONTRIBUTORS]:
        login = str(item.get("login", "anonymous"))
        url = item.get("avatar_url")
        avatars[login] = fetch_avatar(url) if url else None
    contrib_svg = build_contributors_svg(contributors, avatars, total_contributors)
    write_if_changed(os.path.join(args.out, "contributors.svg"), contrib_svg)
    return 0


if __name__ == "__main__":
    sys.exit(main())
