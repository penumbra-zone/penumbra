#!/usr/bin/env python3
"""mdBook preprocessor that converts $...$ and $$...$$ math to \\(...\\) and \\[...\\]
while protecting TeX syntax from pulldown-cmark emphasis/link/HTML parsing."""

import json
import re
import sys

# Backslash followed by ASCII punctuation is unescaped by CommonMark;
# double it so pulldown-cmark emits a single backslash for MathJax.
_PUNCT_BS_RE = re.compile(r'\\([!"#$%&\'()*+,\-./:;<=>?@\[\\\]^_`{|}~ ])')
_MD_ACTIVE_CHARS = set("_*[]~^`")


def escape_md_math(tex: str) -> str:
    # Step 1: Protect existing backslash-escaped punctuation (e.g. \\, \{, \}, \_, \|, \,).
    # Leave backslash-letter sequences (\mathbb, \frac, etc.) untouched.
    out = []
    i = 0
    n = len(tex)
    while i < n:
        ch = tex[i]
        if ch == "\\" and i + 1 < n:
            nxt = tex[i + 1]
            if nxt in '!"#$%&\'()*+,-./:;<=>?@[\\]^_`{|}~ ':
                # Double the backslash so pulldown-cmark yields `\<nxt>` verbatim.
                out.append("\\\\")
                # Escape < and > even if preceded by a backslash
                if nxt == "<":
                    out.append("&lt;")
                elif nxt == ">":
                    out.append("&gt;")
                elif nxt == "\\":
                    # `\\` -> `\\\\` (4 backslashes -> 2 literal backslashes in output)
                    out.append("\\\\")
                else:
                    out.append(nxt)
                i += 2
                continue
            else:
                out.append(ch)
                i += 1
                continue
        elif ch == "<":
            out.append("&lt;")
        elif ch == ">":
            out.append("&gt;")
        elif ch in _MD_ACTIVE_CHARS:
            out.append("\\")
            out.append(ch)
        else:
            out.append(ch)
        i += 1
    return "".join(out)


def is_escaped(s: str, idx: int) -> bool:
    bs = 0
    j = idx - 1
    while j >= 0 and s[j] == "\\":
        bs += 1
        j -= 1
    return (bs % 2) == 1


def transform_markdown(text: str) -> str:
    out = []
    i = 0
    n = len(text)
    in_fence = False
    fence_char = ""
    fence_len = 0
    at_line_start = True

    while i < n:
        # Handle fenced code blocks at start of line (allow up to 3 leading spaces or blockquote prefixes)
        if at_line_start:
            line_end = text.find("\n", i)
            if line_end == -1:
                line_end = n
            line = text[i:line_end]

            # Strip leading blockquote markers / indentation for fence detection
            stripped = line.lstrip(" ")
            indent = len(line) - len(stripped)
            bq_stripped = stripped
            while bq_stripped.startswith(">"):
                bq_stripped = bq_stripped[1:].lstrip(" ")

            if not in_fence:
                m = re.match(r"(`{3,}|~{3,})", bq_stripped)
                if m and indent <= 3:
                    in_fence = True
                    fence_char = m.group(1)[0]
                    fence_len = len(m.group(1))
                    out.append(line)
                    if line_end < n:
                        out.append("\n")
                    i = line_end + 1 if line_end < n else n
                    at_line_start = True
                    continue
            else:
                m = re.match(r"(" + re.escape(fence_char) + r"{" + str(fence_len) + r",})\s*$", bq_stripped)
                if m:
                    in_fence = False
                out.append(line)
                if line_end < n:
                    out.append("\n")
                i = line_end + 1 if line_end < n else n
                at_line_start = True
                continue

        if in_fence:
            ch = text[i]
            out.append(ch)
            at_line_start = (ch == "\n")
            i += 1
            continue

        ch = text[i]

        # Preserve inline code spans verbatim
        if ch == "`" and not is_escaped(text, i):
            tick_end = i
            while tick_end < n and text[tick_end] == "`":
                tick_end += 1
            tick_len = tick_end - i
            # Find matching closing run of exact length tick_len
            j = tick_end
            found = -1
            while j < n:
                if text[j] == "`":
                    k = j
                    while k < n and text[k] == "`":
                        k += 1
                    if k - j == tick_len:
                        found = k
                        break
                    j = k
                else:
                    j += 1
            if found != -1:
                segment = text[i:found]
                out.append(segment)
                at_line_start = segment.endswith("\n")
                i = found
                continue
            else:
                out.append(text[i:tick_end])
                at_line_start = False
                i = tick_end
                continue

        # Display math: $$...$$
        if ch == "$" and i + 1 < n and text[i + 1] == "$" and not is_escaped(text, i):
            j = i + 2
            found = -1
            while j + 1 < n:
                if text[j] == "$" and text[j + 1] == "$" and not is_escaped(text, j):
                    found = j
                    break
                j += 1
            if found != -1:
                inner = text[i + 2 : found]
                # Emit \\\[ and \\\] so pulldown-cmark outputs literal \[ and \] (never link syntax).
                out.append("\\\\\\[")
                out.append(escape_md_math(inner))
                out.append("\\\\\\]")
                at_line_start = False
                i = found + 2
                continue

        # Inline math: $...$
        if ch == "$" and not is_escaped(text, i):
            if i + 1 < n and not text[i + 1].isspace() and text[i + 1] != "$":
                j = i + 1
                found = -1
                while j < n:
                    # Do not cross blank lines
                    if text[j] == "\n":
                        # Check if next non-space/tab char is another newline
                        k = j + 1
                        while k < n and text[k] in " \t":
                            k += 1
                        if k < n and text[k] == "\n":
                            break
                    # Skip inline code spans inside candidate check? No, math shouldn't contain backticks
                    if text[j] == "$" and not is_escaped(text, j):
                        # Closing $ must not be preceded by whitespace and not followed by digit
                        if j > i + 1 and not text[j - 1].isspace():
                            if j + 1 >= n or not text[j + 1].isdigit():
                                found = j
                                break
                    j += 1
                if found != -1:
                    inner = text[i + 1 : found]
                    # Avoid false positives on two currency amounts separated by long prose containing newlines/markdown
                    # Wait: allow multiline inline math, just skip if it contains `$$` or is clearly empty.
                    if inner and not inner.startswith("$") and "$$" not in inner:
                        out.append("\\\\(")
                        out.append(escape_md_math(inner))
                        out.append("\\\\)")
                        at_line_start = False
                        i = found + 1
                        continue

        out.append(ch)
        at_line_start = (ch == "\n")
        i += 1

    return "".join(out)


def process_items(items):
    for item in items:
        if not isinstance(item, dict):
            continue
        chapter = item.get("Chapter")
        if chapter is not None:
            chapter["content"] = transform_markdown(chapter.get("content", ""))
            sub_items = chapter.get("sub_items")
            if sub_items:
                process_items(sub_items)


def main():
    if len(sys.argv) > 1 and sys.argv[1] == "supports":
        sys.exit(0)
    data = json.load(sys.stdin)
    if isinstance(data, list) and len(data) == 2:
        _context, book = data
    else:
        book = data
    # mdbook 0.5 uses "items"; older versions use "sections"
    sections = book.get("sections")
    if sections is not None:
        process_items(sections)
    items = book.get("items")
    if items is not None:
        process_items(items)
    json.dump(book, sys.stdout)


if __name__ == "__main__":
    main()
