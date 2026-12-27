import { Fragment, type ReactNode } from "react";

interface MarkdownNotesProps {
  markdown: string;
  onOpenExternalUrl: (url: string) => void;
  baseHeadingLevel?: 3 | 4;
}

interface ListItem {
  text: string;
  children: ListNode[];
}

interface ListNode {
  ordered: boolean;
  start: number;
  items: ListItem[];
}

interface RawListItem {
  indent: number;
  ordered: boolean;
  start: number;
  text: string;
}

type BlockNode =
  | { kind: "heading"; level: number; text: string }
  | { kind: "code"; text: string }
  | { kind: "hr" }
  | { kind: "quote"; lines: string[] }
  | { kind: "list"; list: ListNode }
  | { kind: "paragraph"; lines: string[] };

const ORDERED_LIST_RE = /^(\s*)(\d+)[.)]\s+(.*)$/;
const UNORDERED_LIST_RE = /^(\s*)[-*+]\s+(.*)$/;
const HEADING_RE = /^(#{1,6})\s+(.*)$/;
const HR_RE = /^\s*(?:[-*_]\s*){3,}$/;
const FENCE_OPEN_RE = /^ {0,3}(`{3,}|~{3,})(.*)$/;
const BR_TAG_RE = /^<br\s*\/?>/i;
const SAFE_INLINE_ANCHOR_RE =
  /^<a\s+[^>]*href=(?:"(https:\/\/[^"\s<>]+)"|'(https:\/\/[^'\s<>]+)')[^>]*>([\s\S]*?)<\/a>/i;
const UNICODE_WORD_RE = /[\p{L}\p{N}]/u;
const ESCAPABLE_CHAR_RE = /[\\`*_{}[\]()#+\-.!~<>]/;
const HTML_ENTITY_MAP: Record<string, string> = {
  "&amp;": "&",
  "&lt;": "<",
  "&gt;": ">",
  "&quot;": '"',
  "&#39;": "'",
  "&#x27;": "'",
};

function decodeBasicHtmlEntities(value: string): string {
  return value.replace(
    /&(?:amp|lt|gt|quot|#39|#x27);/gi,
    (entity) => HTML_ENTITY_MAP[entity.toLowerCase()] ?? entity
  );
}

function isSafeHttpsUrl(rawUrl: string): boolean {
  try {
    const parsed = new URL(rawUrl.trim());
    return parsed.protocol === "https:" && Boolean(parsed.hostname);
  } catch {
    return false;
  }
}

function matchOpeningFence(line: string): { char: string; len: number } | null {
  const m = FENCE_OPEN_RE.exec(line);
  if (!m) {
    return null;
  }
  const marker = m[1];
  const info = m[2];
  const char = marker[0];
  if (char === "`" && info.includes("`")) {
    return null;
  }
  return { char, len: marker.length };
}

function isClosingFence(line: string, fenceChar: string, fenceLen: number): boolean {
  const trimmed = line.replace(/^ {0,3}/, "");
  let count = 0;
  while (count < trimmed.length && trimmed[count] === fenceChar) {
    count += 1;
  }
  return count >= fenceLen && trimmed.slice(count).trim().length === 0;
}

function findClosingBacktickRun(
  text: string,
  from: number,
  tickLen: number
): number {
  let idx = from;
  while (idx < text.length) {
    if (text[idx] === "`") {
      let runEnd = idx;
      while (runEnd < text.length && text[runEnd] === "`") {
        runEnd += 1;
      }
      if (runEnd - idx === tickLen) {
        return idx;
      }
      idx = runEnd;
    } else {
      idx += 1;
    }
  }
  return -1;
}

function stripHtmlComments(raw: string): string {
  let result = "";
  let i = 0;
  let fence: { char: string; len: number } | null = null;

  while (i < raw.length) {
    const atLineStart = i === 0 || raw[i - 1] === "\n";

    if (atLineStart) {
      const nlIdx = raw.indexOf("\n", i);
      const lineEnd = nlIdx === -1 ? raw.length : nlIdx;
      const line = raw.slice(i, lineEnd);
      const lineWithBreak = nlIdx === -1 ? line : `${line}\n`;

      if (fence) {
        result += lineWithBreak;
        if (isClosingFence(line, fence.char, fence.len)) {
          fence = null;
        }
        i = nlIdx === -1 ? raw.length : nlIdx + 1;
        continue;
      }

      const openFence = matchOpeningFence(line);
      if (openFence) {
        fence = openFence;
        result += lineWithBreak;
        i = nlIdx === -1 ? raw.length : nlIdx + 1;
        continue;
      }
    }

    if (raw[i] === "\\" && i + 1 < raw.length) {
      result += raw.slice(i, i + 2);
      i += 2;
      continue;
    }

    if (raw[i] === "`") {
      let tickEnd = i;
      while (tickEnd < raw.length && raw[tickEnd] === "`") {
        tickEnd += 1;
      }
      const tickLen = tickEnd - i;
      const closeTick = findClosingBacktickRun(raw, tickEnd, tickLen);
      if (closeTick !== -1) {
        result += raw.slice(i, closeTick + tickLen);
        i = closeTick + tickLen;
      } else {
        result += raw.slice(i, tickEnd);
        i = tickEnd;
      }
      continue;
    }

    if (raw.startsWith("<!--", i)) {
      const closeComment = raw.indexOf("-->", i + 4);
      if (closeComment !== -1) {
        i = closeComment + 3;
        continue;
      }
      result += "<!--";
      i += 4;
      continue;
    }

    result += raw[i];
    i += 1;
  }

  return result;
}

function stripCodeForLanguageCheck(raw: string): string {
  let result = "";
  let i = 0;
  let fence: { char: string; len: number } | null = null;

  while (i < raw.length) {
    const atLineStart = i === 0 || raw[i - 1] === "\n";

    if (atLineStart) {
      const nlIdx = raw.indexOf("\n", i);
      const lineEnd = nlIdx === -1 ? raw.length : nlIdx;
      const line = raw.slice(i, lineEnd);

      if (fence) {
        result += " ";
        if (isClosingFence(line, fence.char, fence.len)) {
          fence = null;
        }
        i = nlIdx === -1 ? raw.length : nlIdx + 1;
        continue;
      }

      const openFence = matchOpeningFence(line);
      if (openFence) {
        fence = openFence;
        result += " ";
        i = nlIdx === -1 ? raw.length : nlIdx + 1;
        continue;
      }
    }

    if (raw[i] === "`") {
      let tickEnd = i;
      while (tickEnd < raw.length && raw[tickEnd] === "`") {
        tickEnd += 1;
      }
      const tickLen = tickEnd - i;
      const closeTick = findClosingBacktickRun(raw, tickEnd, tickLen);
      if (closeTick !== -1) {
        result += " ";
        i = closeTick + tickLen;
      } else {
        result += raw.slice(i, tickEnd);
        i = tickEnd;
      }
      continue;
    }

    result += raw[i];
    i += 1;
  }

  return result;
}

function isBlockStart(line: string): boolean {
  const trimmed = line.trim();
  return (
    matchOpeningFence(line) !== null ||
    HEADING_RE.test(trimmed) ||
    HR_RE.test(trimmed) ||
    trimmed.startsWith(">") ||
    UNORDERED_LIST_RE.test(line) ||
    ORDERED_LIST_RE.test(line)
  );
}

function buildListBlocks(rawItems: RawListItem[]): ListNode[] {
  const roots: ListNode[] = [];
  const stack: { indent: number; list: ListNode }[] = [];

  for (const raw of rawItems) {
    while (stack.length > 0 && raw.indent < stack[stack.length - 1].indent) {
      stack.pop();
    }

    if (
      stack.length > 0 &&
      raw.indent === stack[stack.length - 1].indent &&
      stack[stack.length - 1].list.ordered !== raw.ordered
    ) {
      stack.pop();
    }

    if (stack.length === 0) {
      const newList: ListNode = {
        ordered: raw.ordered,
        start: raw.ordered ? raw.start : 1,
        items: [],
      };
      roots.push(newList);
      stack.push({ indent: raw.indent, list: newList });
    } else if (raw.indent > stack[stack.length - 1].indent) {
      const parentList = stack[stack.length - 1].list;
      const parentItem = parentList.items[parentList.items.length - 1];
      const childList: ListNode = {
        ordered: raw.ordered,
        start: raw.ordered ? raw.start : 1,
        items: [],
      };
      if (parentItem) {
        parentItem.children.push(childList);
      } else {
        roots.push(childList);
      }
      stack.push({ indent: raw.indent, list: childList });
    }

    stack[stack.length - 1].list.items.push({
      text: raw.text,
      children: [],
    });
  }

  return roots;
}

function parseBlocks(markdown: string): BlockNode[] {
  const cleaned = stripHtmlComments(markdown.replace(/\r\n?/g, "\n"));
  const lines = cleaned.split("\n");
  const blocks: BlockNode[] = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];
    const trimmed = line.trim();

    if (!trimmed) {
      i += 1;
      continue;
    }

    const openFence = matchOpeningFence(line);
    if (openFence) {
      const codeLines: string[] = [];
      i += 1;
      while (i < lines.length && !isClosingFence(lines[i], openFence.char, openFence.len)) {
        codeLines.push(lines[i]);
        i += 1;
      }
      if (i < lines.length && isClosingFence(lines[i], openFence.char, openFence.len)) {
        i += 1;
      }
      blocks.push({ kind: "code", text: codeLines.join("\n") });
      continue;
    }

    const headingMatch = HEADING_RE.exec(trimmed);
    if (headingMatch) {
      blocks.push({
        kind: "heading",
        level: headingMatch[1].length,
        text: headingMatch[2].replace(/\s+#+\s*$/, "").trim(),
      });
      i += 1;
      continue;
    }

    if (HR_RE.test(trimmed)) {
      blocks.push({ kind: "hr" });
      i += 1;
      continue;
    }

    if (trimmed.startsWith(">")) {
      const quoteLines: string[] = [];
      while (i < lines.length && lines[i].trim().startsWith(">")) {
        quoteLines.push(lines[i].trim().replace(/^>\s?/, ""));
        i += 1;
      }
      blocks.push({ kind: "quote", lines: quoteLines });
      continue;
    }

    if (UNORDERED_LIST_RE.test(line) || ORDERED_LIST_RE.test(line)) {
      const rawItems: RawListItem[] = [];
      while (i < lines.length) {
        const cur = lines[i];
        const orderedMatch = ORDERED_LIST_RE.exec(cur);
        const unorderedMatch = orderedMatch ? null : UNORDERED_LIST_RE.exec(cur);
        const m = orderedMatch ?? unorderedMatch;
        if (!m) {
          break;
        }
        const ordered = Boolean(orderedMatch);
        const indent = m[1].replace(/\t/g, "  ").length;
        const start = orderedMatch ? Number.parseInt(orderedMatch[2], 10) : 1;
        const itemText = ordered ? m[3] : m[2];
        rawItems.push({
          indent,
          ordered,
          start: Number.isFinite(start) ? start : 1,
          text: itemText.trim(),
        });
        i += 1;
      }
      for (const list of buildListBlocks(rawItems)) {
        blocks.push({ kind: "list", list });
      }
      continue;
    }

    const paraLines: string[] = [];
    while (i < lines.length) {
      const cur = lines[i];
      if (!cur.trim() || isBlockStart(cur)) {
        break;
      }
      paraLines.push(cur.trim());
      i += 1;
    }
    if (paraLines.length > 0) {
      blocks.push({ kind: "paragraph", lines: paraLines });
    }
  }

  return blocks;
}

function renderExternalAnchor(
  url: string,
  label: ReactNode,
  key: string,
  onOpenExternalUrl: (url: string) => void
): ReactNode {
  return (
    <a
      key={key}
      href={url}
      rel="noreferrer"
      onClick={(event) => {
        event.preventDefault();
        onOpenExternalUrl(url);
      }}
      className="cursor-pointer text-[#60cdff] underline decoration-[#60cdff]/50 underline-offset-2 transition-colors hover:text-[#8ad9ff] hover:decoration-[#8ad9ff]"
    >
      {label}
    </a>
  );
}

function trimBareUrlSuffix(rawUrl: string): string {
  let clean = rawUrl;
  while (clean.length > 0 && /[.,;:!?)*_]$/.test(clean)) {
    if (clean.endsWith(")")) {
      const opens = (clean.match(/\(/g) ?? []).length;
      const closes = (clean.match(/\)/g) ?? []).length;
      if (closes <= opens) {
        break;
      }
    }
    clean = clean.slice(0, -1);
  }
  return clean;
}

function findNextSpecialIndex(text: string, from: number): number {
  let earliest = text.length;
  for (let idx = from; idx < text.length; idx += 1) {
    const ch = text[idx];
    if (
      ch === "\\" ||
      ch === "`" ||
      ch === "[" ||
      (ch === "!" && text[idx + 1] === "[") ||
      ch === "*" ||
      ch === "_" ||
      ch === "~" ||
      ch === "<" ||
      ch === "\n" ||
      (ch === "h" && text.startsWith("https://", idx))
    ) {
      earliest = idx;
      break;
    }
  }
  return earliest;
}

function findMatchingCloseBracket(text: string, startIndex: number): number {
  let depth = 0;
  for (let idx = startIndex; idx < text.length; idx += 1) {
    const ch = text[idx];
    if (ch === "\\") {
      idx += 1;
      continue;
    }
    if (ch === "`") {
      let tickEnd = idx;
      while (tickEnd < text.length && text[tickEnd] === "`") {
        tickEnd += 1;
      }
      const closeTick = findClosingBacktickRun(text, tickEnd, tickEnd - idx);
      if (closeTick !== -1) {
        idx = closeTick + (tickEnd - idx) - 1;
        continue;
      }
      idx = tickEnd - 1;
      continue;
    }
    if (ch === "[") {
      depth += 1;
    } else if (ch === "]") {
      if (depth === 0) {
        return idx;
      }
      depth -= 1;
    }
  }
  return -1;
}

function findClosingDelimiter(
  text: string,
  marker: string,
  from: number,
  checkWordBoundary: boolean
): number {
  let idx = from;
  while (idx <= text.length - marker.length) {
    if (text[idx] === "\\") {
      idx += 2;
      continue;
    }
    if (text[idx] === "`") {
      let tickEnd = idx;
      while (tickEnd < text.length && text[tickEnd] === "`") {
        tickEnd += 1;
      }
      const closeTick = findClosingBacktickRun(text, tickEnd, tickEnd - idx);
      if (closeTick !== -1) {
        idx = closeTick + (tickEnd - idx);
        continue;
      }
      idx = tickEnd;
      continue;
    }
    if (text.startsWith(marker, idx)) {
      const prevChar = idx > 0 ? text[idx - 1] : "";
      const afterIdx = idx + marker.length;
      const nextChar = afterIdx < text.length ? text[afterIdx] : "";
      const innerOk = idx > from && prevChar !== " " && prevChar !== "\n";
      const boundaryOk = !checkWordBoundary || !UNICODE_WORD_RE.test(nextChar);
      const notLongerSingle =
        marker.length === 1
          ? prevChar !== marker && nextChar !== marker
          : true;
      if (innerOk && boundaryOk && notLongerSingle) {
        return idx;
      }
    }
    idx += 1;
  }
  return -1;
}

export function findMatchingCloseParen(text: string, startIndex: number): number {
  let depth = 0;
  for (let idx = startIndex; idx < text.length; idx += 1) {
    const ch = text[idx];
    if (ch === "(") {
      depth += 1;
    } else if (ch === ")") {
      if (depth === 0) {
        return idx;
      }
      depth -= 1;
    }
  }
  return -1;
}

export function renderInline(
  text: string,
  onOpenExternalUrl: (url: string) => void,
  keyPrefix = "in",
  depth = 0,
  insideLink = false
): ReactNode[] {
  if (depth > 4) {
    return [text];
  }

  const nodes: ReactNode[] = [];
  let pos = 0;
  let seq = 0;

  while (pos < text.length) {
    const remaining = text.slice(pos);

    if (remaining.startsWith("\n")) {
      nodes.push(<br key={`${keyPrefix}-br-${seq++}`} />);
      pos += 1;
      continue;
    }

    // 0. Backslash-экранирование
    if (
      remaining.startsWith("\\") &&
      remaining.length > 1 &&
      ESCAPABLE_CHAR_RE.test(remaining[1])
    ) {
      nodes.push(remaining[1]);
      pos += 2;
      continue;
    }

    // 1. Инлайн-код `...` / ``...`` (не интерпретируем `<br>` и прочий Markdown внутри кода)
    if (remaining.startsWith("`")) {
      let tickCount = 0;
      while (tickCount < remaining.length && remaining[tickCount] === "`") {
        tickCount += 1;
      }
      const closeTick = findClosingBacktickRun(remaining, tickCount, tickCount);
      if (closeTick !== -1) {
        let codeText = remaining.slice(tickCount, closeTick);
        if (
          codeText.length >= 2 &&
          codeText.startsWith(" ") &&
          codeText.endsWith(" ") &&
          codeText.trim().length > 0
        ) {
          codeText = codeText.slice(1, -1);
        }
        nodes.push(
          <code
            key={`${keyPrefix}-code-${seq++}`}
            className="rounded bg-[#262626] px-1 py-0.5 font-mono text-[11px] text-[#e8e8e8]"
          >
            {codeText}
          </code>
        );
        pos += closeTick + tickCount;
        continue;
      }
      nodes.push(remaining.slice(0, tickCount));
      pos += tickCount;
      continue;
    }

    // 1b. HTML-перенос <br> / <br/> вне инлайн-кода
    const brMatch = remaining.startsWith("<") ? BR_TAG_RE.exec(remaining) : null;
    if (brMatch) {
      nodes.push(<br key={`${keyPrefix}-br-${seq++}`} />);
      pos += brMatch[0].length;
      continue;
    }

    // 2. HTML-ссылка <a href="https://...">текст</a>
    const htmlAnchorMatch = remaining.startsWith("<")
      ? SAFE_INLINE_ANCHOR_RE.exec(remaining)
      : null;
    if (htmlAnchorMatch) {
      const rawUrl = htmlAnchorMatch[1] || htmlAnchorMatch[2];
      const decodedUrl = decodeBasicHtmlEntities(rawUrl);
      const rawInner = htmlAnchorMatch[3].replace(/<[^>]+>/g, "").trim();
      const innerLabel = decodeBasicHtmlEntities(rawInner) || decodedUrl;
      const key = `${keyPrefix}-ha-${seq++}`;
      if (!insideLink && isSafeHttpsUrl(decodedUrl)) {
        nodes.push(renderExternalAnchor(decodedUrl, innerLabel, key, onOpenExternalUrl));
      } else {
        nodes.push(<Fragment key={key}>{innerLabel}</Fragment>);
      }
      pos += htmlAnchorMatch[0].length;
      continue;
    }

    // 2b. Изображение ![alt](url) — не делаем удалённые запросы, показываем только alt
    if (remaining.startsWith("![")) {
      const closeBracket = findMatchingCloseBracket(remaining, 2);
      if (closeBracket > 1 && remaining[closeBracket + 1] === "(") {
        const closeParen = findMatchingCloseParen(remaining, closeBracket + 2);
        if (closeParen > closeBracket + 2) {
          const alt = remaining.slice(2, closeBracket).trim();
          if (alt) {
            nodes.push(decodeBasicHtmlEntities(alt));
          }
          pos += closeParen + 1;
          continue;
        }
      }
    }

    // 3. Markdown-ссылка [label](url) с поддержкой вложенных [] и сбалансированных () в URL
    if (remaining.startsWith("[")) {
      const closeBracket = findMatchingCloseBracket(remaining, 1);
      if (closeBracket > 0 && remaining[closeBracket + 1] === "(") {
        const closeParen = findMatchingCloseParen(remaining, closeBracket + 2);
        if (closeParen > closeBracket + 2) {
          const label = remaining.slice(1, closeBracket);
          const rawUrl = remaining.slice(closeBracket + 2, closeParen).trim();
          const urlPart = decodeBasicHtmlEntities(rawUrl.split(/\s+/)[0] ?? "");
          const key = `${keyPrefix}-link-${seq++}`;

          if (!insideLink && isSafeHttpsUrl(urlPart)) {
            nodes.push(
              renderExternalAnchor(
                urlPart,
                renderInline(label, onOpenExternalUrl, `${key}-lbl`, depth + 1, true),
                key,
                onOpenExternalUrl
              )
            );
          } else {
            nodes.push(
              <Fragment key={key}>
                {renderInline(label, onOpenExternalUrl, `${key}-txt`, depth + 1, insideLink)}
              </Fragment>
            );
          }
          pos += closeParen + 1;
          continue;
        }
      }
    }

    // 4. Автоссылка https://...
    if (remaining.startsWith("https://")) {
      const stopMatch = /[\s<>"'\]*`]/.exec(remaining);
      const rawCandidate = stopMatch ? remaining.slice(0, stopMatch.index) : remaining;
      const cleanUrl = trimBareUrlSuffix(rawCandidate);
      if (cleanUrl.length > "https://".length && isSafeHttpsUrl(cleanUrl)) {
        if (!insideLink) {
          nodes.push(
            renderExternalAnchor(
              cleanUrl,
              cleanUrl,
              `${keyPrefix}-url-${seq++}`,
              onOpenExternalUrl
            )
          );
        } else {
          nodes.push(cleanUrl);
        }
        pos += cleanUrl.length;
        continue;
      }
    }

    // 5a. Жирный курсив ***...*** или ___...___
    if (remaining.startsWith("***") || remaining.startsWith("___")) {
      const marker = remaining.slice(0, 3);
      const prevChar = pos > 0 ? text[pos - 1] : " ";
      const firstInner = remaining[3];
      const allowOpen =
        (marker === "***" || !UNICODE_WORD_RE.test(prevChar)) &&
        Boolean(firstInner) &&
        firstInner !== " " &&
        firstInner !== "\n";
      const closeIdx = allowOpen
        ? findClosingDelimiter(remaining, marker, 3, marker === "___")
        : -1;
      if (closeIdx > 3) {
        const inner = remaining.slice(3, closeIdx);
        const key = `${keyPrefix}-bem-${seq++}`;
        nodes.push(
          <strong key={key} className="font-semibold text-[#f3f3f3]">
            <em className="italic text-[#f3f3f3]">
              {renderInline(inner, onOpenExternalUrl, key, depth + 1, insideLink)}
            </em>
          </strong>
        );
        pos += closeIdx + 3;
        continue;
      }
    }

    // 5b. Жирный текст **...** или __...__
    if (remaining.startsWith("**") || remaining.startsWith("__")) {
      const marker = remaining.slice(0, 2);
      const prevChar = pos > 0 ? text[pos - 1] : " ";
      const firstInner = remaining[2];
      const allowOpen =
        (marker === "**" || !UNICODE_WORD_RE.test(prevChar)) &&
        Boolean(firstInner) &&
        firstInner !== " " &&
        firstInner !== "\n";
      const closeIdx = allowOpen
        ? findClosingDelimiter(remaining, marker, 2, marker === "__")
        : -1;
      if (closeIdx > 2) {
        const inner = remaining.slice(2, closeIdx);
        const key = `${keyPrefix}-b-${seq++}`;
        nodes.push(
          <strong key={key} className="font-semibold text-[#f3f3f3]">
            {renderInline(inner, onOpenExternalUrl, key, depth + 1, insideLink)}
          </strong>
        );
        pos += closeIdx + 2;
        continue;
      }
    }

    // 6. Зачёркнутый текст ~~...~~
    if (remaining.startsWith("~~")) {
      const closeIdx = findClosingDelimiter(remaining, "~~", 2, false);
      if (closeIdx > 2) {
        const key = `${keyPrefix}-del-${seq++}`;
        nodes.push(
          <del key={key} className="text-[#8f8f8f]">
            {renderInline(
              remaining.slice(2, closeIdx),
              onOpenExternalUrl,
              key,
              depth + 1,
              insideLink
            )}
          </del>
        );
        pos += closeIdx + 2;
        continue;
      }
    }

    // 7. Курсив *...* или _..._
    if (
      (remaining.startsWith("*") && !remaining.startsWith("**")) ||
      (remaining.startsWith("_") && !remaining.startsWith("__"))
    ) {
      const marker = remaining[0];
      const prevChar = pos > 0 ? text[pos - 1] : " ";
      const firstInner = remaining[1];
      const allowOpen =
        (marker === "*" || !UNICODE_WORD_RE.test(prevChar)) &&
        Boolean(firstInner) &&
        firstInner !== " " &&
        firstInner !== "\n";
      const closeIdx = allowOpen
        ? findClosingDelimiter(remaining, marker, 1, marker === "_")
        : -1;
      if (closeIdx > 1) {
        const key = `${keyPrefix}-em-${seq++}`;
        nodes.push(
          <em key={key} className="italic text-[#d8d8d8]">
            {renderInline(
              remaining.slice(1, closeIdx),
              onOpenExternalUrl,
              key,
              depth + 1,
              insideLink
            )}
          </em>
        );
        pos += closeIdx + 1;
        continue;
      }
    }

    // Обычный текст до следующего спецсимвола
    const nextSpecial = findNextSpecialIndex(text, pos + 1);
    nodes.push(text.slice(pos, nextSpecial));
    pos = nextSpecial;
  }

  return nodes;
}

/**
 * Возвращает `true`, если текст не пустой и содержит мало кириллицы (< 15% от всех букв),
 * без учёта HTML-комментариев, блоков кода, инлайн-кода, HTTPS/HTTP-ссылок, HTML-тегов и сущностей.
 */
export function shouldShowTranslateButton(markdown: string): boolean {
  const withoutComments = stripHtmlComments(markdown.replace(/\r\n?/g, "\n"));
  const withoutCode = stripCodeForLanguageCheck(withoutComments);
  const cleaned = withoutCode
    .replace(/https?:\/\/[^\s<>"'\]]+/gi, " ")
    .replace(/<\/?[a-zA-Z][^>]*>/g, " ")
    .replace(/&(?:#\d+|#x[0-9a-fA-F]+|[a-zA-Z][a-zA-Z0-9]*);/g, " ");
  const allLetters = cleaned.match(/\p{L}/gu);
  if (!allLetters || allLetters.length === 0) {
    return false;
  }
  const cyrillicLetters = cleaned.match(/\p{Script=Cyrillic}/gu);
  const cyrillicCount = cyrillicLetters ? cyrillicLetters.length : 0;
  return cyrillicCount / allLetters.length < 0.15;
}

function renderListNode(
  list: ListNode,
  keyPrefix: string,
  onOpenExternalUrl: (url: string) => void
): ReactNode {
  const ListTag = list.ordered ? "ol" : "ul";
  return (
    <ListTag
      key={keyPrefix}
      start={list.ordered && list.start !== 1 ? list.start : undefined}
      className={`space-y-1 pl-4 ${
        list.ordered ? "list-decimal" : "list-disc"
      } marker:text-[#808080]`}
    >
      {list.items.map((item, itemIdx) => {
        const itemKey = `${keyPrefix}-li-${itemIdx}`;
        return (
          <li key={itemKey} className="space-y-1">
            <span>{renderInline(item.text, onOpenExternalUrl, itemKey)}</span>
            {item.children.map((child, childIdx) =>
              renderListNode(child, `${itemKey}-ch-${childIdx}`, onOpenExternalUrl)
            )}
          </li>
        );
      })}
    </ListTag>
  );
}

export function MarkdownNotes({
  markdown,
  onOpenExternalUrl,
  baseHeadingLevel = 3,
}: MarkdownNotesProps) {
  const blocks = parseBlocks(markdown);

  return (
    <div className="space-y-2 text-xs leading-relaxed break-words text-[#d0d0d0]">
      {blocks.map((block, idx) => {
        const blockKey = `blk-${idx}`;
        switch (block.kind) {
          case "heading": {
            const HeadingTag =
              baseHeadingLevel === 4
                ? block.level <= 2
                  ? "h4"
                  : "h5"
                : block.level <= 2
                  ? "h3"
                  : "h4";
            return (
              <HeadingTag
                key={blockKey}
                className={
                  block.level <= 2
                    ? "pt-1 text-[13px] font-semibold text-[#f3f3f3] first:pt-0"
                    : "pt-0.5 text-xs font-semibold text-[#e6e6e6] first:pt-0"
                }
              >
                {renderInline(block.text, onOpenExternalUrl, blockKey)}
              </HeadingTag>
            );
          }

          case "code":
            return (
              <pre
                key={blockKey}
                className="overflow-x-auto rounded border border-[#323232] bg-[#161616] px-2.5 py-2 font-mono text-[11px] leading-snug text-[#dcdcdc]"
              >
                <code>{block.text}</code>
              </pre>
            );

          case "hr":
            return <hr key={blockKey} className="border-t border-[#333333]" />;

          case "quote":
            return (
              <blockquote
                key={blockKey}
                className="space-y-1 border-l-2 border-[#474747] pl-3 text-[#b5b5b5]"
              >
                {block.lines.map((line, lineIdx) => (
                  <p key={`${blockKey}-q-${lineIdx}`}>
                    {renderInline(line, onOpenExternalUrl, `${blockKey}-q-${lineIdx}`)}
                  </p>
                ))}
              </blockquote>
            );

          case "list":
            return renderListNode(block.list, blockKey, onOpenExternalUrl);

          case "paragraph":
            return (
              <p key={blockKey}>
                {block.lines.map((line, lineIdx) => (
                  <Fragment key={`${blockKey}-p-${lineIdx}`}>
                    {lineIdx > 0 && " "}
                    {renderInline(line, onOpenExternalUrl, `${blockKey}-p-${lineIdx}`)}
                  </Fragment>
                ))}
              </p>
            );
        }
      })}
    </div>
  );
}
