import { Fragment, type ReactNode } from "react";

interface MarkdownNotesProps {
  markdown: string;
  onOpenExternalUrl: (url: string) => void;
}

interface ListItem {
  indent: number;
  text: string;
}

type BlockNode =
  | { kind: "heading"; level: number; text: string }
  | { kind: "code"; text: string }
  | { kind: "hr" }
  | { kind: "quote"; lines: string[] }
  | { kind: "list"; ordered: boolean; items: ListItem[] }
  | { kind: "paragraph"; lines: string[] };

const ORDERED_LIST_RE = /^(\s*)(\d+)[.)]\s+(.*)$/;
const UNORDERED_LIST_RE = /^(\s*)[-*+]\s+(.*)$/;
const HEADING_RE = /^(#{1,6})\s+(.*)$/;
const HR_RE = /^\s*(?:[-*_]\s*){3,}$/;
const SAFE_INLINE_ANCHOR_RE =
  /^<a\s+[^>]*href=(?:"(https:\/\/[^"\s<>]+)"|'(https:\/\/[^'\s<>]+)')[^>]*>([\s\S]*?)<\/a>/i;

function isSafeHttpsUrl(rawUrl: string): boolean {
  try {
    const parsed = new URL(rawUrl.trim());
    return parsed.protocol === "https:" && Boolean(parsed.hostname);
  } catch {
    return false;
  }
}

function stripHtmlComments(raw: string): string {
  return raw.replace(/<!--[\s\S]*?-->/g, "");
}

function isBlockStart(line: string): boolean {
  const trimmed = line.trim();
  return (
    trimmed.startsWith("```") ||
    HEADING_RE.test(trimmed) ||
    HR_RE.test(trimmed) ||
    trimmed.startsWith(">") ||
    UNORDERED_LIST_RE.test(line) ||
    ORDERED_LIST_RE.test(line)
  );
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

    if (trimmed.startsWith("```")) {
      const codeLines: string[] = [];
      i += 1;
      while (i < lines.length && !lines[i].trim().startsWith("```")) {
        codeLines.push(lines[i]);
        i += 1;
      }
      if (i < lines.length && lines[i].trim().startsWith("```")) {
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

    const unorderedMatch = UNORDERED_LIST_RE.exec(line);
    const orderedMatch = ORDERED_LIST_RE.exec(line);
    if (unorderedMatch || orderedMatch) {
      const ordered = Boolean(orderedMatch);
      const items: ListItem[] = [];
      while (i < lines.length) {
        const cur = lines[i];
        const m = ordered ? ORDERED_LIST_RE.exec(cur) : UNORDERED_LIST_RE.exec(cur);
        if (!m) {
          break;
        }
        const indentSpaces = (ordered ? m[1] : m[1]).replace(/\t/g, "  ").length;
        const itemText = ordered ? m[3] : m[2];
        items.push({
          indent: Math.min(3, Math.floor(indentSpaces / 2)),
          text: itemText.trim(),
        });
        i += 1;
      }
      blocks.push({ kind: "list", ordered, items });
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
  while (clean.length > 0 && /[.,;:!?)]$/.test(clean)) {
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
      ch === "`" ||
      ch === "[" ||
      ch === "*" ||
      ch === "_" ||
      ch === "~" ||
      ch === "<" ||
      (ch === "h" && text.startsWith("https://", idx))
    ) {
      earliest = idx;
      break;
    }
  }
  return earliest;
}

const BR_TAG_RE = /^<br\s*\/?>/i;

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
  depth = 0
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

    // 1. Инлайн-код `...` (не интерпретируем `<br>` и прочий Markdown внутри кода)
    if (remaining.startsWith("`")) {
      const endTick = remaining.indexOf("`", 1);
      if (endTick > 1) {
        nodes.push(
          <code
            key={`${keyPrefix}-code-${seq++}`}
            className="rounded bg-[#262626] px-1 py-0.5 font-mono text-[11px] text-[#e8e8e8]"
          >
            {remaining.slice(1, endTick)}
          </code>
        );
        pos += endTick + 1;
        continue;
      }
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
      const url = htmlAnchorMatch[1] || htmlAnchorMatch[2];
      const innerLabel = htmlAnchorMatch[3].replace(/<[^>]+>/g, "").trim() || url;
      const key = `${keyPrefix}-ha-${seq++}`;
      if (isSafeHttpsUrl(url)) {
        nodes.push(renderExternalAnchor(url, innerLabel, key, onOpenExternalUrl));
      } else {
        nodes.push(<Fragment key={key}>{innerLabel}</Fragment>);
      }
      pos += htmlAnchorMatch[0].length;
      continue;
    }

    // 3. Markdown-ссылка [label](url) с поддержкой сбалансированных скобок внутри URL
    if (remaining.startsWith("[")) {
      const closeBracket = remaining.indexOf("]", 1);
      if (closeBracket > 0 && remaining[closeBracket + 1] === "(") {
        const closeParen = findMatchingCloseParen(remaining, closeBracket + 2);
        if (closeParen > closeBracket + 2) {
          const label = remaining.slice(1, closeBracket);
          const rawUrl = remaining.slice(closeBracket + 2, closeParen).trim();
          const urlPart = rawUrl.split(/\s+/)[0] ?? "";
          const key = `${keyPrefix}-link-${seq++}`;

          if (isSafeHttpsUrl(urlPart)) {
            nodes.push(
              renderExternalAnchor(
                urlPart,
                renderInline(label, onOpenExternalUrl, `${key}-lbl`, depth + 1),
                key,
                onOpenExternalUrl
              )
            );
          } else {
            nodes.push(
              <Fragment key={key}>
                {renderInline(label, onOpenExternalUrl, `${key}-txt`, depth + 1)}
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
      const wsMatch = /\s/.exec(remaining);
      const rawCandidate = wsMatch ? remaining.slice(0, wsMatch.index) : remaining;
      const cleanUrl = trimBareUrlSuffix(rawCandidate);
      if (cleanUrl.length > "https://".length && isSafeHttpsUrl(cleanUrl)) {
        nodes.push(
          renderExternalAnchor(
            cleanUrl,
            cleanUrl,
            `${keyPrefix}-url-${seq++}`,
            onOpenExternalUrl
          )
        );
        pos += cleanUrl.length;
        continue;
      }
    }

    // 5. Жирный текст **...** или __...__
    if (remaining.startsWith("**") || remaining.startsWith("__")) {
      const marker = remaining.slice(0, 2);
      const prevChar = pos > 0 ? text[pos - 1] : " ";
      const allowOpen = marker === "**" || !/[a-zA-Z0-9]/.test(prevChar);
      const closeIdx = allowOpen ? remaining.indexOf(marker, 2) : -1;
      if (closeIdx > 2) {
        const inner = remaining.slice(2, closeIdx);
        const key = `${keyPrefix}-b-${seq++}`;
        nodes.push(
          <strong key={key} className="font-semibold text-[#f3f3f3]">
            {renderInline(inner, onOpenExternalUrl, key, depth + 1)}
          </strong>
        );
        pos += closeIdx + 2;
        continue;
      }
    }

    // 6. Зачёркнутый текст ~~...~~
    if (remaining.startsWith("~~")) {
      const closeIdx = remaining.indexOf("~~", 2);
      if (closeIdx > 2) {
        const key = `${keyPrefix}-del-${seq++}`;
        nodes.push(
          <del key={key} className="text-[#8f8f8f]">
            {renderInline(remaining.slice(2, closeIdx), onOpenExternalUrl, key, depth + 1)}
          </del>
        );
        pos += closeIdx + 2;
        continue;
      }
    }

    // 7. Курсив *...*
    if (remaining.startsWith("*") && !remaining.startsWith("**")) {
      const closeIdx = remaining.indexOf("*", 1);
      if (closeIdx > 1 && !remaining.slice(1, closeIdx).startsWith(" ")) {
        const key = `${keyPrefix}-em-${seq++}`;
        nodes.push(
          <em key={key} className="italic text-[#d8d8d8]">
            {renderInline(remaining.slice(1, closeIdx), onOpenExternalUrl, key, depth + 1)}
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
 * без учёта блоков кода, инлайн-кода и HTTPS-ссылок.
 */
export function shouldShowTranslateButton(markdown: string): boolean {
  const withoutCodeAndUrls = markdown
    .replace(/```[\s\S]*?```/g, " ")
    .replace(/~~~[\s\S]*?~~~/g, " ")
    .replace(/`[^`]*`/g, " ")
    .replace(/https?:\/\/\S+/gi, " ");
  const allLetters = withoutCodeAndUrls.match(/\p{L}/gu);
  if (!allLetters || allLetters.length === 0) {
    return false;
  }
  const cyrillicLetters = withoutCodeAndUrls.match(/\p{Script=Cyrillic}/gu);
  const cyrillicCount = cyrillicLetters ? cyrillicLetters.length : 0;
  return cyrillicCount / allLetters.length < 0.15;
}

export function MarkdownNotes({ markdown, onOpenExternalUrl }: MarkdownNotesProps) {
  const blocks = parseBlocks(markdown);

  return (
    <div className="space-y-2 text-xs leading-relaxed break-words text-[#d0d0d0]">
      {blocks.map((block, idx) => {
        const blockKey = `blk-${idx}`;
        switch (block.kind) {
          case "heading": {
            const HeadingTag = block.level <= 2 ? "h3" : "h4";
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

          case "list": {
            const ListTag = block.ordered ? "ol" : "ul";
            return (
              <ListTag
                key={blockKey}
                className={`space-y-1 pl-4 ${
                  block.ordered ? "list-decimal" : "list-disc"
                } marker:text-[#808080]`}
              >
                {block.items.map((item, itemIdx) => (
                  <li
                    key={`${blockKey}-li-${itemIdx}`}
                    style={
                      item.indent > 0
                        ? { marginInlineStart: `${item.indent * 0.85}rem` }
                        : undefined
                    }
                  >
                    {renderInline(item.text, onOpenExternalUrl, `${blockKey}-li-${itemIdx}`)}
                  </li>
                ))}
              </ListTag>
            );
          }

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
