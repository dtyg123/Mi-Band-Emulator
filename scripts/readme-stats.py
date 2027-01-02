#!/usr/bin/env python3
"""生成 README 的贡献者图与 Star 星图（assets/*.svg），仅依赖标准库。

由 .github/workflows/readme-stats.yml 定时运行：
GITHUB_TOKEN=$(gh auth token) python3 scripts/readme-stats.py
"""

import argparse, base64, datetime as dt, json, math, os, re, sys, time
import urllib.error, urllib.request
from xml.sax.saxutils import escape

API, UA = "https://api.github.com", "mi-band-emulator-readme-stats"
FONT = "-apple-system,BlinkMacSystemFont,'Segoe UI','Noto Sans','PingFang SC','Microsoft YaHei',sans-serif"
CHART_W, MAX, MAX_STAR_PAGES = 768, 98, 50  # 7 列 × 14 行恰好排满 98 位贡献者
TILE_W, TILE_GAP, TILE_H, TILE_ROW_GAP, FOOTER_H = 96, 10, 88, 8, 38


def request(url, token=None, accept="application/vnd.github+json", raw=False, retries=3, with_headers=False):
    headers = {"User-Agent": UA, "Accept": accept}
    if token: headers["Authorization"] = f"Bearer {token}"
    if url.startswith(API): headers["X-GitHub-Api-Version"] = "2022-11-28"
    for attempt in range(retries):
        last = attempt + 1 == retries
        try:
            with urllib.request.urlopen(urllib.request.Request(url, headers=headers), timeout=30) as resp:
                body, response_headers = resp.read(), resp.headers
            data = body if raw else json.loads(body.decode())
            return (data, response_headers) if with_headers else data
        except urllib.error.HTTPError as exc:
            if exc.code not in (429, 500, 502, 503, 504) or last: raise
            wait = exc.headers.get("Retry-After")
            delay = float(wait) if wait and wait.isdigit() else 2.0 * (attempt + 1)
        except (urllib.error.URLError, TimeoutError, ConnectionError):
            if last: raise
            delay = 2.0 * (attempt + 1)
        time.sleep(min(delay, 30.0))


def fetch_star_dates(repo, token, total):
    dates, truncated = [], False
    pages = min(MAX_STAR_PAGES, max(1, math.ceil(total / 100)))
    for page in range(1, pages + 1):
        items = request(f"{API}/repos/{repo}/stargazers?per_page=100&page={page}", token,
                        accept="application/vnd.github.star+json")
        dates += [dt.datetime.strptime(i["starred_at"], "%Y-%m-%dT%H:%M:%SZ").date()
                  for i in items if i.get("starred_at")]
        if len(items) < 100: break
        if page == MAX_STAR_PAGES and total > MAX_STAR_PAGES * 100: truncated = True
    return sorted(dates), truncated


def fetch_contributors(repo, token):
    """按 GitHub 默认排序返回前 98 位贡献者，并用分页头取总人数。"""
    items = request(f"{API}/repos/{repo}/contributors?per_page={MAX}&anon=0", token) or []
    first, headers = request(f"{API}/repos/{repo}/contributors?per_page=1&anon=0", token, with_headers=True)
    if not first: return items, 0
    match = re.search(r'[?&]page=(\d+)>[^<]*;\s*rel="last"', headers.get("Link", ""))
    return items, int(match.group(1)) if match else len(first)


def fetch_avatar(url):
    sized = f"{url}{'&' if '?' in url else '?'}s=96"
    try:
        data = request(sized, accept="image/png,image/jpeg,image/*", raw=True, retries=2)
    except Exception as exc:  # 头像失败不应阻塞整张图
        print(f"warning: 头像下载失败 {url}: {exc}", file=sys.stderr)
        return None
    for magic, mime in ((b"\x89PNG", "image/png"), (b"\xff\xd8\xff", "image/jpeg")):
        if data.startswith(magic): return mime, base64.b64encode(data).decode()
    if data[:4] == b"RIFF" and data[8:12] == b"WEBP":
        return "image/webp", base64.b64encode(data).decode()
    print(f"warning: 无法识别的头像格式 {url}", file=sys.stderr)
    return None


# 文字元素都带 .t 类，字体族只声明一次；其余类只写填充、字号和字重。
STAR_LIGHT = """
.title{fill:#1f2328;font-size:15px;font-weight:600}
.muted{fill:#656d76;font-size:11px}
.axis-label{fill:#656d76;font-size:10.5px}
.grid{stroke:#d8dee4;stroke-width:1;stroke-dasharray:3 4}
.axis{stroke:#d0d7de;stroke-width:1}
.line{fill:none;stroke:#0969da;stroke-width:2;stroke-linejoin:round;stroke-linecap:round}
.area-from{stop-color:#0969da;stop-opacity:.26}
.area-to{stop-color:#0969da;stop-opacity:0}
.dot{fill:#0969da}
.total{fill:#0969da;font-size:12px;font-weight:600}
.empty{fill:#8b949e;font-size:13px}
.bg{fill:transparent}
"""
STAR_DARK = """
.title{fill:#e6edf3}
.muted,.axis-label{fill:#8b949e}
.grid{stroke:#21262d}
.axis{stroke:#30363d}
.line{stroke:#58a6ff}
.area-from{stop-color:#58a6ff;stop-opacity:.28}
.area-to{stop-color:#58a6ff;stop-opacity:0}
.dot{fill:#58a6ff}
.total{fill:#58a6ff}
.empty{fill:#6e7681}
"""
CONTRIB_LIGHT = """
.bg{fill:transparent}
.count{fill:#656d76;font-size:11px}
.login{fill:#1f2328;font-size:12px;font-weight:600}
.ring{fill:none;stroke:#d0d7de;stroke-width:1.5}
.fallback{fill:#ddf4ff}
.fallback-text{fill:#0969da;font-size:22px;font-weight:600}
"""
CONTRIB_DARK = """
.count{fill:#8b949e}
.login{fill:#e6edf3}
.ring{stroke:#30363d}
.fallback{fill:#1c2d41}
.fallback-text{fill:#58a6ff}
"""


def style_block(light, dark):
    pad = lambda css, s: "".join(f"{s}{line}\n" for line in css.strip().splitlines())
    return (f"    <style>\n      .t {{ font-family: {FONT}; }}\n{pad(light, '      ')}"
            f"      @media (prefers-color-scheme: dark) {{\n{pad(dark, '        ')}      }}\n    </style>\n")


def nice_step(raw):
    if raw <= 1: return 1
    base = 10.0 ** math.floor(math.log10(raw))
    return next(m * base for m in (1, 2, 2.5, 5, 10) if raw <= m * base)


def pchip_slopes(xs, ys):
    """Fritsch-Carlson 单调三次 Hermite 斜率，保证平滑曲线只升不降。"""
    n = len(xs)
    if n < 2: return [0.0] * n
    h = [xs[i + 1] - xs[i] for i in range(n - 1)]
    delta = [(ys[i + 1] - ys[i]) / h[i] if h[i] else 0.0 for i in range(n - 1)]
    if n == 2: return [delta[0], delta[0]]
    slopes = [0.0] * n
    for i in range(1, n - 1):
        if delta[i - 1] * delta[i] > 0:
            w1, w2 = 2 * h[i] + h[i - 1], h[i] + 2 * h[i - 1]
            slopes[i] = (w1 + w2) / (w1 / delta[i - 1] + w2 / delta[i])
    def endpoint(h0, h1, d0, d1):
        value = ((2 * h0 + h1) * d0 - h0 * d1) / (h0 + h1)
        if value * d0 <= 0: return 0.0
        return 3 * d0 if d0 * d1 <= 0 and abs(value) > 3 * abs(d0) else value
    slopes[0] = endpoint(h[0], h[1], delta[0], delta[1])
    slopes[-1] = endpoint(h[-1], h[-2], delta[-1], delta[-2])
    return slopes


def smooth_curve(points):
    xs, ys = zip(*points)
    m = pchip_slopes(xs, ys)
    parts = [f"M {xs[0]:.2f} {ys[0]:.2f}"]
    for i in range(len(xs) - 1):
        h = xs[i + 1] - xs[i]
        parts.append(f"C {xs[i] + h / 3:.2f} {ys[i] + m[i] * h / 3:.2f} "
                     f"{xs[i + 1] - h / 3:.2f} {ys[i + 1] - m[i + 1] * h / 3:.2f} {xs[i + 1]:.2f} {ys[i + 1]:.2f}")
    return " ".join(parts)


def date_ticks(start, end):
    """按时间跨度自动选择日期刻度：跨度越长，相邻刻度间隔越大。"""
    span = (end - start).days
    if span <= 0: return [(start, start.strftime("%Y-%m-%d"))]
    if span < 60:
        step = next(s for s in (1, 2, 3, 5, 7, 14) if span / s <= 7)
        fmt = "%m-%d" if start.year == end.year else "%Y-%m-%d"
        return [((d := start + dt.timedelta(days=o)), d.strftime(fmt)) for o in range(0, span + 1, step)]
    step = next(s for s in (1, 2, 3, 6, 12, 24, 60, 120) if span / (s * 30.44) <= 7)
    fmt = "%Y" if step >= 12 else "%Y-%m"
    base = start.year * 12 + start.month - 1
    ticks = [((d := dt.date(m // 12, m % 12 + 1, 1)), d.strftime(fmt))
             for m in range(base, end.year * 12 + end.month)
             if (m - base) % step == 0 and dt.date(m // 12, m % 12 + 1, 1) >= start]
    if len(ticks) < 2:  # 跨度较短且错过月份对齐点时，按天均分 5 个刻度
        step = max(1, round(span / 4))
        ticks = [((d := min(start + dt.timedelta(days=i * step), end)), d.strftime("%Y-%m-%d")) for i in range(5)]
    return ticks


def build_star_svg(dates, total, today, created=None, truncated=False):
    w, h = CHART_W, 336
    left, right, top, bottom = 56, 24, 56, 46
    plot_w, plot_h = w - left - right, h - top - bottom
    start = min(created or (dates[0] if dates else today), today)  # 横轴从建仓日算起
    end = max(today, dates[-1]) if dates else today
    span = max((end - start).days, 1)  # 当天建仓时保留 1 天最小跨度
    x_of = lambda days: left + days / span * plot_w
    ymax_raw = max(total * 1.15, 4.0)
    step = nice_step(ymax_raw / 4)
    ymax = step * math.ceil(ymax_raw / step)
    y_of = lambda value: top + plot_h - value / ymax * plot_h

    counts = {}
    for day in dates: counts[day] = counts.get(day, 0) + 1
    running, points = 0, []
    for day in sorted(counts):
        running += counts[day]
        points.append((float(max((day - start).days, 0)), float(running)))
    has_data = total > 0 and bool(points)
    if has_data:
        if points[0][0] > 0: points.insert(0, (0.0, 0.0))
        if points[-1][0] < span: points.append((float(span), points[-1][1]))
        if len(points) == 1: points.append((float(span), points[0][1]))

    total_label = f"{total} Star" + ("（仅统计最近 5000 个）" if truncated else "")
    parts = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" '
        f'role="img" aria-labelledby="star-title star-desc">',
        '  <title id="star-title">Star 星图</title>',
        f'  <desc id="star-desc">自 {start.isoformat()} 建仓以来的累计 Star 走势，'
        f'当前共 {total} 个 Star，更新于 {today.isoformat()}。</desc>',
        style_block(STAR_LIGHT, STAR_DARK),
        '  <defs><linearGradient id="star-area" x1="0" y1="0" x2="0" y2="1">'
        '<stop offset="0%" class="area-from"/><stop offset="100%" class="area-to"/></linearGradient></defs>',
        f'  <rect class="bg" width="{w}" height="{h}"/>',
        f'  <text class="t total" x="{w - right}" y="30" text-anchor="end">{escape(total_label)}</text>',
        f'  <text class="t muted" x="{w - right}" y="{h - 10}" text-anchor="end">更新于 {today.isoformat()}</text>',
    ]
    base_y = y_of(0)
    ticks = [] if has_data else [0.0]
    if has_data:
        tick = 0.0
        while tick <= ymax + 1e-6:
            ticks.append(tick)
            tick += step
    for value in ticks:
        y = y_of(value)
        parts.append(f'  <line class="{"axis" if value == 0 else "grid"}" x1="{left}" y1="{y:.1f}" '
                     f'x2="{w - right}" y2="{y:.1f}"/>')
        parts.append(f'  <text class="t axis-label" x="{left - 10}" y="{y + 3.5:.1f}" '
                     f'text-anchor="end">{value:g}</text>')
    for day, label in date_ticks(start, end):
        x = x_of(float((day - start).days))
        anchor = "start" if x < left + 16 else "end" if x > w - right - 16 else "middle"
        parts.append(f'  <text class="t axis-label" x="{x:.1f}" y="{h - bottom + 18}" '
                     f'text-anchor="{anchor}">{label}</text>')
    if not has_data:
        parts.append(f'  <text class="t empty" x="{left + plot_w / 2:.1f}" y="{top + plot_h / 2:.1f}" '
                     f'text-anchor="middle">尚无 Star，等待第一颗星标</text>')
    else:
        pixels = [(x_of(offset), y_of(value)) for offset, value in points]
        curve = smooth_curve(pixels)
        x_left, x_right = x_of(0.0), x_of(float(span))
        parts.append(f'  <path class="area" d="{curve} L {x_right:.2f} {base_y:.2f} '
                     f'L {x_left:.2f} {base_y:.2f} Z" fill="url(#star-area)"/>')
        parts.append(f'  <path class="line" d="{curve}"/>')
        parts.append(f'  <circle class="dot" cx="{pixels[-1][0]:.2f}" cy="{pixels[-1][1]:.2f}" r="3.5"/>')
    return "\n".join(parts + ["</svg>"]) + "\n"


def build_contributors_svg(contributors, avatars, total=None):
    entries = contributors[:MAX]
    total = len(contributors) if total is None else max(total, len(contributors))
    tiles = len(entries)
    cols = max(1, min(tiles, 7))
    rows = max(1, math.ceil(tiles / cols))
    w, top_pad = CHART_W, 12
    h = top_pad + rows * TILE_H + (rows - 1) * TILE_ROW_GAP + FOOTER_H

    def tile_origin(index):
        row, col = divmod(index, cols)
        count = min(cols, tiles - row * cols)
        row_left = (w - (count * TILE_W + (count - 1) * TILE_GAP)) / 2
        return row_left + col * (TILE_W + TILE_GAP), top_pad + row * (TILE_H + TILE_ROW_GAP)

    desc = f"仓库贡献者头像与昵称，共 {total} 人" + (f"，仅显示前 {MAX} 位。" if total > tiles else "。")
    parts = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" '
        f'role="img" aria-labelledby="contrib-title contrib-desc">',
        '  <title id="contrib-title">贡献者</title>',
        f'  <desc id="contrib-desc">{desc}</desc>',
        style_block(CONTRIB_LIGHT, CONTRIB_DARK),
    ]
    defs, body = [], []
    for index, item in enumerate(entries):
        tx, ty = tile_origin(index)
        cx, cy = tx + TILE_W / 2, ty + 34
        login = str(item.get("login", "anonymous"))
        avatar = avatars.get(login)
        if avatar:
            mime, b64 = avatar
            defs.append(f'    <clipPath id="avatar-{index}"><circle cx="{cx:.1f}" cy="{cy:.1f}" r="28"/></clipPath>')
            body.append(f'  <image x="{cx - 28:.1f}" y="{cy - 28:.1f}" width="56" height="56" '
                        f'preserveAspectRatio="xMidYMid slice" clip-path="url(#avatar-{index})" '
                        f'href="data:{mime};base64,{b64}"/>')
        else:
            body.append(f'  <circle class="fallback" cx="{cx:.1f}" cy="{cy:.1f}" r="28"/>')
            body.append(f'  <text class="t fallback-text" x="{cx:.1f}" y="{cy + 8:.1f}" '
                        f'text-anchor="middle">{escape(login[:1].upper() or "?")}</text>')
        shown = login if len(login) <= 13 else login[:12] + "…"
        body.append(f'  <circle class="ring" cx="{cx:.1f}" cy="{cy:.1f}" r="28"/>\n'
                    f'  <text class="t login" x="{cx:.1f}" y="{ty + 82:.1f}" '
                    f'text-anchor="middle">{escape(shown)}</text>')
    if defs: parts.append("  <defs>\n" + "\n".join(defs) + "\n  </defs>")
    parts.append(f'  <rect class="bg" width="{w}" height="{h}"/>')
    parts.extend(body)
    footer = f"共 {total} 位贡献者" + (f"，仅显示前 {MAX} 位" if total > tiles else "")
    parts.append(f'  <text class="t count" x="{w / 2:.1f}" y="{h - 12}" text-anchor="middle">{footer}</text>')
    return "\n".join(parts + ["</svg>"]) + "\n"


def write_if_changed(path, content):
    if os.path.exists(path):
        with open(path, "r", encoding="utf-8", newline="") as handle:
            if handle.read() == content:
                print(f"unchanged: {path}")
                return False
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path + ".tmp", "w", encoding="utf-8", newline="\n") as handle:
        handle.write(content)
    os.replace(path + ".tmp", path)
    print(f"updated: {path}")
    return True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", ""), help="owner/name")
    parser.add_argument("--out", default="assets", help="输出目录")
    args = parser.parse_args()
    if "/" not in args.repo: parser.error("需要 --repo owner/name 或环境变量 GITHUB_REPOSITORY")
    token = os.environ.get("GITHUB_TOKEN") or None
    today = dt.datetime.now(dt.timezone.utc).date()
    info = request(f"{API}/repos/{args.repo}", token)
    total_stars = int(info.get("stargazers_count", 0) or 0)
    created_raw = str(info.get("created_at", "") or "")
    created = (dt.datetime.strptime(created_raw, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=dt.timezone.utc).date()
               if created_raw else None)
    dates, truncated = fetch_star_dates(args.repo, token, total_stars)
    write_if_changed(os.path.join(args.out, "star-history.svg"),
                     build_star_svg(dates, max(total_stars, len(dates)), today, created, truncated))
    # 保持 GitHub 默认顺序（按提交次数从多到少），不在本地重排。
    contributors, total_contributors = fetch_contributors(args.repo, token)
    avatars = {str(i.get("login", "anonymous")): fetch_avatar(i["avatar_url"]) if i.get("avatar_url") else None
               for i in contributors[:MAX]}
    write_if_changed(os.path.join(args.out, "contributors.svg"),
                     build_contributors_svg(contributors, avatars, max(total_contributors, len(contributors))))
    return 0


if __name__ == "__main__":
    sys.exit(main())
