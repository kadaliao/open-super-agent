"""检查界面翻译（CI 里也跑，有问题时退出码是 1）。只用标准库，不连数据库：

    python3 server/scripts/check_i18n.py

- 后端：server/ 里 t!("…")、Later::new("…") 这些用到的句子，和 assets/sources.json 里给用户看的文字（事件来源的标题、说明、
  参数……），osa/locales/en.json 里都要有英文；
- 前端：web/src 里 t('…')、tn('…')、tc('场景', '…') 用到的句子，web/src/locales/en.json 里都要有英文，
  而且给用户看的中文都要包进 t()（确实不用翻的那一行，行尾注释 i18n-ignore）；
- 两边的占位符要对得上，英文里不能有中文。多余的句子只列出来，不算错。
"""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CRATE = ROOT / "server" / "crates" / "osa"
CJK = re.compile(r"[㐀-鿿＀-￯　-〿]")
HAN = re.compile(r"[㐀-鿿]")
PH = re.compile(r"\{(\w+)\}")
ESC = {"n": "\n", "t": "\t"}

RS_T = re.compile(r'\b(?:t!|n_|t0|t_in|both|i18n::t|Later::new|Later::plain)\(\s*"((?:\\.|[^"\\])*)"')
# t('…') / tn("…")，tc('场景', '…')：取引号里的内容
_Q = r"""(['"`])((?:\\.|(?!\{q}).)*?)\{q}"""
JS_T = re.compile(r"\b(?:t|tn)\(\s*" + _Q.format(q=1), re.S)
JS_TC = re.compile(r"\btc\(\s*" + _Q.format(q=1) + r"\s*,\s*" + _Q.format(q=3), re.S)


def unescape(s: str) -> str:
    return re.sub(r"\\(.)", lambda m: ESC.get(m[1], m[1]), s)


def texts(v, skip: tuple[str, ...] = ()) -> list[str]:
    """一份 JSON 里所有的文字，不看 skip 里的键。"""
    if isinstance(v, str):
        return [v]
    if isinstance(v, dict):
        v = [x for k, x in v.items() if k not in skip]
    return [s for x in v for s in texts(x, skip)] if isinstance(v, list) else []


def backend() -> tuple[dict[str, list[str]], set[str]]:
    """后端用到的句子 -> 在哪；另外返回源码和数据里出现过的所有文字：常量表里的句子不经过 t!()，看它们有没有用到靠这个。"""
    keys: dict[str, list[str]] = {}
    seen: set[str] = set()
    for f in sorted((CRATE / "src").rglob("*.rs")):
        src = re.sub(r"^\s*//.*$", "", f.read_text(), flags=re.M)   # 注释里的例子不算
        src = re.sub(r"\\\n\s*", "", src)   # 行尾的反斜杠：下一行接着写，行号会比实际的小一点
        for m in RS_T.finditer(src):
            keys.setdefault(unescape(m[1]), []).append(f"{f.relative_to(ROOT)}:{src.count(chr(10), 0, m.start()) + 1}")
        seen.add(unescape(src))
    sources = CRATE / "assets" / "sources.json"
    for s in texts(json.loads(sources.read_text()), skip=("sample", "params")):   # 示例事件、预填的参数不翻
        if HAN.search(s):
            keys.setdefault(s, []).append(str(sources.relative_to(ROOT)))
    for f in sorted((CRATE / "assets").glob("*.json")):
        seen.update(texts(json.loads(f.read_text())))
    return keys, seen


def strip_js_comments(src: str) -> str:
    # 粗略去掉注释：/* … */、{/* … */} 和 // …（前面是空白或行首，避免误伤网址）；保留换行，行号不变
    src = re.sub(r"/\*.*?\*/", lambda m: "\n" * m[0].count("\n"), src, flags=re.S)
    return re.sub(r"(^|\s)//.*$", r"\1", src, flags=re.M)


def frontend() -> tuple[dict[str, list[str]], list[str]]:
    """前端用到的句子 -> 在哪；还没包进 t() 的中文。"""
    keys: dict[str, list[str]] = {}
    left: list[str] = []
    for f in sorted((ROOT / "web" / "src").rglob("*.ts*")):
        rel = f.relative_to(ROOT)
        raw_lines = f.read_text().split("\n")
        src = strip_js_comments("\n".join(raw_lines))
        found = [(m, None, m[2]) for m in JS_T.finditer(src)] + [(m, m[2], m[4]) for m in JS_TC.finditer(src)]
        for m, ctx, key in found:
            where = f"{rel}:{src.count(chr(10), 0, m.start()) + 1}"
            if "${" in key:
                keys.setdefault("!template", []).append(where)
                continue
            key = unescape(key)
            keys.setdefault(f"{unescape(ctx)}::{key}" if ctx else key, []).append(where)
        rest = JS_TC.sub(lambda m: " " * len(m[0]), JS_T.sub(lambda m: " " * len(m[0]), src))
        for i, ln in enumerate(rest.split("\n")):
            if HAN.search(ln) and "i18n-ignore" not in raw_lines[i]:
                left.append(f"{rel}:{i + 1}: {ln.strip()[:120]}")
    return keys, left


def report(name: str, used: dict[str, list[str]], path: Path, seen: set[str] | frozenset[str] = frozenset()) -> int:
    d = json.loads(path.read_text())
    bad = 0
    for w in used.pop("!template", []):
        print(f"  {w}: 翻译的键不能是带 ${{}} 的模板字符串，改成 {{名字}} 占位符")
        bad += 1
    plain = {k.split("::", 1)[-1] for k in used}
    missing = [k for k in used if k not in d and not ("::" in k and k.split("::", 1)[1] in d)]
    unused = [k for k in d if k not in used and k not in plain and not any(k in s for s in seen)]
    for k in missing:
        print(f"  缺翻译 {used[k][0]}: {k!r}")
    for k in unused:
        print(f"  多余的 {k!r}")
    for k, v in d.items():
        want = set(PH.findall(k.split("::", 1)[-1]))
        forms = v if isinstance(v, list) else [v]
        if isinstance(v, list) and len(v) != 2:
            print(f"  单复数要正好两个 {k!r}")
            bad += 1
        for i, s in enumerate(forms):
            # 单数那个可以不写 {n}："Every hour"；其余的占位符要和中文一样
            got = set(PH.findall(s)) if isinstance(s, str) else set()
            ok = got <= want and want - got <= {"n"} if isinstance(v, list) and i == 0 else got == want
            if not isinstance(s, str) or not s:
                print(f"  空的翻译 {k!r}")
            elif not ok:
                print(f"  占位符对不上 {k!r} → {s!r}")
            elif CJK.search(s):
                print(f"  英文里有中文 {k!r} → {s!r}")
            else:
                continue
            bad += 1
    print(f"{name}：用到 {len(used)} 句，en.json {len(d)} 句，缺 {len(missing)}，多余 {len(unused)}")
    return bad + len(missing)


def main() -> int:
    print("后端 server/")
    keys, seen = backend()
    bad = report("后端", keys, ROOT / "osa" / "locales" / "en.json", seen)
    print("前端 web/src/")
    keys, left = frontend()
    bad += report("前端", keys, ROOT / "web" / "src" / "locales" / "en.json")
    for ln in left:
        print("  没翻译 " + ln)
    print(f"前端还有 {len(left)} 行中文没包进 t()（数据、协议标记这类不用翻的，在行尾注释 i18n-ignore）")
    return bad + len(left)


if __name__ == "__main__":
    sys.exit(1 if main() else 0)
