import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";

describe("MarkdownNotes", () => {
  it("renders links with nested parentheses, preserves <br> in code, and converts bare <br>", async () => {
    const server = await createServer({
      logLevel: "error",
      server: { middlewareMode: true },
      appType: "custom",
    });

    try {
      const { MarkdownNotes } = await server.ssrLoadModule("/src/components/MarkdownNotes.tsx");

      const wikiHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "See [Wiki](https://en.wikipedia.org/wiki/Foo_(bar)) for details.",
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(
        wikiHtml,
        /href="https:\/\/en\.wikipedia\.org\/wiki\/Foo_\(bar\)"/
      );
      assert.match(wikiHtml, />Wiki<\/a> for details\./);

      const brInCodeHtml = renderToStaticMarkup(
        createElement(MarkdownNotes, {
          markdown: "Literal `<br>` and `<br/>` stay inside code.<br>Outside breaks.",
          onOpenExternalUrl: () => {},
        })
      );
      assert.match(brInCodeHtml, /<code[^>]*>&lt;br&gt;<\/code>/);
      assert.match(brInCodeHtml, /<code[^>]*>&lt;br\/&gt;<\/code>/);
      assert.match(brInCodeHtml, /stay inside code\.<br\/>Outside breaks\./);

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
});
