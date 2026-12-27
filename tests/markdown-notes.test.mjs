import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";

async function loadModule() {
  const server = await createServer({
    logLevel: "error",
    server: { middlewareMode: true },
    appType: "custom",
  });
  const mod = await server.ssrLoadModule("/src/components/MarkdownNotes.tsx");
  return { server, mod };
}

describe("MarkdownNotes", () => {
  it("renders headings, respects trailing hashes and baseHeadingLevel", async () => {
    const { server, mod } = await loadModule();
    try {
      const { MarkdownNotes } = mod;
      const html = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "# Title ##\n\n## Sub\n\n### Deep",
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(html, /<h3[^>]*>Title<\/h3>/);
      assert.match(html, /<h3[^>]*>Sub<\/h3>/);
      assert.match(html, /<h4[^>]*>Deep<\/h4>/);

      const nestedHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "## Settings Heading\n\n### Subheading",
          onOpenExternalUrl: () => {},
          baseHeadingLevel: 4,
        })
      );
      assert.match(nestedHtml, /<h4[^>]*>Settings Heading<\/h4>/);
      assert.match(nestedHtml, /<h5[^>]*>Subheading<\/h5>/);
    } finally {
      await server.close();
    }
  });

  it("handles fenced code blocks (~~~, 4-backtick, unclosed) and HTML comments safely", async () => {
    const { server, mod } = await loadModule();
    try {
      const { MarkdownNotes } = mod;

      const tildeHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "~~~bash\n<!-- keep comment -->\necho hi\n~~~",
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(tildeHtml, /<pre[^>]*><code[^>]*>&lt;!-- keep comment --&gt;\necho hi<\/code><\/pre>/);

      const fourBacktickHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "````md\n```\n<!-- inside inner fence -->\n```\n````",
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(fourBacktickHtml, /```\n&lt;!-- inside inner fence --&gt;\n```/);

      const unclosedFenceHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "```js\nconst a = 1;\n<!-- kept -->",
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(unclosedFenceHtml, /<pre[^>]*><code[^>]*>const a = 1;\n&lt;!-- kept --&gt;<\/code><\/pre>/);

      const inlineAndCommentHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown:
            "Before<!-- removed --> after `<!-- kept -->` and ````foo <!-- also kept -->```` <!-- unclosed stays visible",
          onOpenExternalUrl: () => {},
        })
      );
      assert.doesNotMatch(inlineAndCommentHtml, /removed/);
      assert.match(inlineAndCommentHtml, /Before after/);
      assert.match(inlineAndCommentHtml, /<code[^>]*>&lt;!-- kept --&gt;<\/code>/);
      assert.match(inlineAndCommentHtml, /<code[^>]*>foo &lt;!-- also kept --&gt;<\/code>/);
      assert.match(inlineAndCommentHtml, /&lt;!-- unclosed stays visible/);
    } finally {
      await server.close();
    }
  });

  it("renders links, HTML entities (no double-decoding), autolinks, nested brackets, and badges", async () => {
    const { server, mod } = await loadModule();
    try {
      const { MarkdownNotes, findMatchingCloseParen } = mod;

      assert.equal(findMatchingCloseParen("foo(bar))rest", 0), 8);
      assert.equal(findMatchingCloseParen("a(b(c))", 0), -1);
      assert.equal(findMatchingCloseParen("a(b)c)", 0), 5);

      const wikiHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "See [Wiki](https://en.wikipedia.org/wiki/Foo_(bar)) for details.",
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(wikiHtml, /href="https:\/\/en\.wikipedia\.org\/wiki\/Foo_\(bar\)"/);
      assert.match(wikiHtml, />Wiki<\/a> for details\./);

      const entityAnchorHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown:
            '<a href="https://example.com/?a=1&amp;b=2">Tom &amp; Jerry &amp;lt;tag&amp;gt;</a>',
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(entityAnchorHtml, /href="https:\/\/example\.com\/\?a=1&amp;b=2"/);
      assert.match(entityAnchorHtml, />Tom &amp; Jerry &amp;lt;tag&amp;gt;<\/a>/);
      assert.doesNotMatch(entityAnchorHtml, /&lt;tag&gt;/);

      const autoLinkHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown:
            'https://example.com/a_b<br>next <https://example.com/angle> "https://example.com/quote" \'https://example.com/apos\' [https://example.com/brk] (https://example.com/par) *https://example.com/star* _https://example.com/under_,',
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(autoLinkHtml, /href="https:\/\/example\.com\/a_b"[^>]*>https:\/\/example\.com\/a_b<\/a><br\/>next/);
      assert.match(autoLinkHtml, /href="https:\/\/example\.com\/angle"/);
      assert.match(autoLinkHtml, /href="https:\/\/example\.com\/quote"/);
      assert.match(autoLinkHtml, /href="https:\/\/example\.com\/apos"/);
      assert.match(autoLinkHtml, /href="https:\/\/example\.com\/brk"/);
      assert.match(autoLinkHtml, /href="https:\/\/example\.com\/par"/);
      assert.match(autoLinkHtml, /href="https:\/\/example\.com\/star"/);
      assert.match(autoLinkHtml, /href="https:\/\/example\.com\/under"/);
      assert.doesNotMatch(autoLinkHtml, /href="[^"]*(?:<br>|&gt;|&quot;|&#x27;|\]|\)|\*|_)"/);

      const nestedBracketHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "[feat [UI]](https://example.com/ui) and [![badge](https://img.shields.io/a.svg)](https://example.com/badge)",
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(nestedBracketHtml, /href="https:\/\/example\.com\/ui"[^>]*>feat \[UI\]<\/a>/);
      assert.match(nestedBracketHtml, /href="https:\/\/example\.com\/badge"[^>]*>badge<\/a>/);
      assert.equal((nestedBracketHtml.match(/<a\b/g) ?? []).length, 2);

      const unsafeHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "Blocked [click](javascript:alert(1)) link.",
          onOpenExternalUrl: () => {},
        })
      );
      assert.doesNotMatch(unsafeHtml, /<a\b/);
      assert.match(unsafeHtml, /Blocked click link\./);
    } finally {
      await server.close();
    }
  });

  it("handles inline code, <br>, escaping, and Unicode emphasis boundaries", async () => {
    const { server, mod } = await loadModule();
    try {
      const { MarkdownNotes } = mod;

      const brInCodeHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "Literal `<br>` and `<br/>` stay inside code.<br>Outside breaks.",
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(brInCodeHtml, /<code[^>]*>&lt;br&gt;<\/code>/);
      assert.match(brInCodeHtml, /<code[^>]*>&lt;br\/&gt;<\/code>/);
      assert.match(brInCodeHtml, /stay inside code\.<br\/>Outside breaks\./);

      const doubleTickHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "Use `` foo `bar` `` and ``baz `qux` `` here.",
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(doubleTickHtml, /<code[^>]*>foo `bar`<\/code>/);
      assert.match(doubleTickHtml, /<code[^>]*>baz `qux` <\/code>/);

      const escapedHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "Escaped \\*star\\* \\`tick\\` \\[not link\\](https://example.com)",
          onOpenExternalUrl: () => {},
        })
      );
      assert.doesNotMatch(escapedHtml, /<em\b/);
      assert.doesNotMatch(escapedHtml, /<code\b/);
      assert.match(escapedHtml, /Escaped \*star\* `tick` \[not link\]/);

      const emphasisHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown:
            "***жирный курсив***, __жирный текст__, _курсив_, foo_bar_baz, привет_мир_ещё",
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(emphasisHtml, /<strong[^>]*><em[^>]*>жирный курсив<\/em><\/strong>/);
      assert.match(emphasisHtml, /<strong[^>]*>жирный текст<\/strong>/);
      assert.match(emphasisHtml, /<em[^>]*>курсив<\/em>/);
      assert.match(emphasisHtml, /foo_bar_baz/);
      assert.match(emphasisHtml, /привет_мир_ещё/);
      assert.doesNotMatch(emphasisHtml, /<em[^>]*>bar<\/em>/);
      assert.doesNotMatch(emphasisHtml, /<em[^>]*>мир<\/em>/);
    } finally {
      await server.close();
    }
  });

  it("renders nested/mixed lists and <ol start>", async () => {
    const { server, mod } = await loadModule();
    try {
      const { MarkdownNotes } = mod;
      const html = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: [
            "- Parent",
            "  3. Child three",
            "  4. Child four",
            "- Second parent",
            "5. Sibling ordered",
            "6. Next ordered",
          ].join("\n"),
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(html, /<ul[^>]*>.*<li[^>]*><span>Parent<\/span><ol start="3"/);
      assert.match(html, /<li><span>Child three<\/span><\/li>|<li[^>]*><span>Child three<\/span><\/li>/);
      assert.match(html, /<\/ol><\/li><li[^>]*><span>Second parent<\/span><\/li><\/ul><ol start="5"/);
    } finally {
      await server.close();
    }
  });

  it("computes shouldShowTranslateButton ignoring comments, code, URLs, tags, and entities", async () => {
    const { server, mod } = await loadModule();
    try {
      const { shouldShowTranslateButton } = mod;

      assert.equal(shouldShowTranslateButton("Fixed a bug in parser and improved speed."), true);
      assert.equal(
        shouldShowTranslateButton("Исправлена ошибка в парсере и ускорена загрузка."),
        false
      );
      assert.equal(shouldShowTranslateButton("```powershell\nnpm run build\n```"), false);
      assert.equal(
        shouldShowTranslateButton(
          "Исправлен баг `handleCancelDownload` и ссылка https://github.com/qpwqp069-sys/Obnovshik"
        ),
        false
      );
      assert.equal(
        shouldShowTranslateButton(
          '<!-- English comment with many Latin words --> Исправлен баг &amp; ускорена работа <a href="https://example.com">ссылка</a>'
        ),
        false
      );
      assert.equal(
        shouldShowTranslateButton("<div>Fixed crash</div> &mdash; <span>performance</span>"),
        true
      );
      assert.equal(
        shouldShowTranslateButton("```js\nconst c = '<!-- English inside code -->';\n```\nИсправлена ошибка"),
        false
      );
      // 3 Cyrillic / 20 total = 0.15 -> false (not strictly < 0.15)
      assert.equal(shouldShowTranslateButton("АБВ abcdefghijklmnopq"), false);
      // 2 Cyrillic / 20 total = 0.10 -> true (< 0.15)
      assert.equal(shouldShowTranslateButton("АБ abcdefghijklmnopqr"), true);
    } finally {
      await server.close();
    }
  });
});
