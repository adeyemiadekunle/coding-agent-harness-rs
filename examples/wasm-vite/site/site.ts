import { existsSync, readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { Marked } from "marked";
import type { Plugin } from "vite";

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(HERE, "..");
const CHANGELOG = resolve(ROOT, "../../CHANGELOG.md");
const ADDRESS = "https://adeyemiadekunle.github.io/kestrel/";

interface Page {
  title: string;
  description: string;
  markdown: () => string;
}

export const PAGES: Record<string, Page> = {
  docs: {
    title: "Instructions",
    description: "Install Kestrel, choose an AI model, set what it may do, add skills and tools, and fix common problems.",
    markdown: () => read("docs.md"),
  },
  mcp: {
    title: "MCP servers",
    description: "Connect Kestrel to Notion, Linear, GitHub and other services with MCP, sign in, and choose what they may do.",
    markdown: () => read("mcp.md"),
  },
  code: {
    title: "Use it in your code",
    description: "Use the Kestrel coding agent from Node.js, Python, Rust, the browser, or any other language.",
    markdown: () => read("code.md"),
  },
  api: {
    title: "For any language",
    description: "The methods, events and addresses of kestrel serve, for using Kestrel from any programming language.",
    markdown: () => read("api.md"),
  },
  changelog: {
    title: "Changelog",
    description: "What is new, changed and fixed in each version of Kestrel.",
    // Work that is not released yet would only confuse.
    markdown: () => part(readFileSync(CHANGELOG, "utf8"), /^## \[\d/m, "").replace(/^## \[([^\]]+)\] - /gm, "## $1, "),
  },
  privacy: {
    title: "Privacy",
    description: "What the Kestrel website and program send, to whom, and what they keep on your computer.",
    markdown: () => read("privacy.md"),
  },
};

/** The text from the start of one heading up to another. An empty end means the rest. */
function part(text: string, start: string | RegExp, end: string): string {
  const from = typeof start === "string" ? text.indexOf(`${start}\n`) : text.search(start);
  const to = end ? text.indexOf(`${end}\n`, from) : text.length;
  if (from < 0 || to < 0) throw new Error(`There is no "${from < 0 ? start : end}" to include.`);
  return text.slice(from, to);
}

/** Reads a page, with the parts of other files that it names, so that each text is in one place. */
function read(name: string): string {
  return readFileSync(resolve(HERE, name), "utf8").replace(
    /^<!-- include (\S+) from "([^"]*)" to "([^"]*)" -->$/gm,
    (_, path: string, start: string, end: string) => {
      const text = part(readFileSync(resolve(ROOT, path), "utf8"), start, end);
      // The headings of a library's guide go under the library's name.
      return path.includes("/sdks/") ? text.replace(/^## /gm, "### ") : text;
    },
  );
}

const escape = (text: string) =>
  text.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]!);

/** Makes the HTML of a page, and the list of its sections. */
export function render(markdown: string): { body: string; sections: { id: string; title: string }[] } {
  const sections: { id: string; title: string }[] = [];
  const used = new Map<string, number>();
  const marked = new Marked({
    renderer: {
      heading({ tokens, depth }) {
        const html = this.parser.parseInline(tokens);
        const title = html.replace(/<[^>]+>/g, "");
        // The same names as on GitHub, so that links work in both places.
        const name = title.toLowerCase().replace(/&#?\w+;/g, "").replace(/[^\p{L}\p{N} _-]/gu, "").replace(/ /g, "-");
        const count = used.get(name) ?? 0;
        used.set(name, count + 1);
        const id = count ? `${name}-${count}` : name;
        if (depth === 2) sections.push({ id, title });
        return `<h${depth} id="${id}"><a href="#${id}">${html}</a></h${depth}>\n`;
      },
    },
  });
  const body = (marked.parse(markdown, { async: false }) as string)
    // A wide table scrolls by itself. One without column names gets no empty row.
    .replace(/<table>\n<thead>\n<tr>\n(?:<th[^>]*><\/th>\n)+<\/tr>\n<\/thead>/g, "<table>")
    .replace(/<table>/g, '<div class="table"><table>')
    .replace(/<\/table>/g, "</table></div>")
    .replaceAll('href="https://github.com/adeyemiadekunle/kestrel#install"', 'href="../docs/#install"')
    // The changelog links to sections of the README, which are on this page.
    .replaceAll('href="README.md#', 'href="../docs/#');
  return { body, sections };
}

export function html(path: string): string {
  const { title, description, markdown } = PAGES[path];
  const { body, sections } = render(markdown());
  const link = (to: string, text: string) =>
    `<a href="../${to}/"${to === path ? ' aria-current="page"' : ""}>${text}</a>`;
  return `<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'" />
    <meta name="color-scheme" content="dark light" />
    <title>${title} · Kestrel</title>
    <meta name="description" content="${escape(description)}" />
    <link rel="canonical" href="${ADDRESS}${path}/" />
    <meta property="og:type" content="website" />
    <meta property="og:site_name" content="Kestrel" />
    <meta property="og:title" content="${title} · Kestrel" />
    <meta property="og:description" content="${escape(description)}" />
    <meta property="og:url" content="${ADDRESS}${path}/" />
    <meta property="og:image" content="${ADDRESS}share.png" />
    <meta name="twitter:card" content="summary_large_image" />
    <!-- In the page itself, because some browsers do not load it from a file. -->
    <link rel="icon" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0.5 1.5 15 15'%3E%3Cpath fill='%23e07a42' d='M1 4l7 3 7-3-5 6-2 4-2-4z'/%3E%3C/svg%3E" type="image/svg+xml" />
    <link rel="icon" href="/favicon.ico" sizes="96x96" />
    <link rel="icon" href="/favicon.png" type="image/png" sizes="96x96" />
    <link rel="apple-touch-icon" href="/apple-touch-icon.png" />
    <link rel="stylesheet" href="/src/style.css" />
    <link rel="stylesheet" href="/site/page.css" />
  </head>
  <body>
    <header>
      <a class="logo" href="../">
        <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M1 4l7 3 7-3-5 6-2 4-2-4z" /></svg>
        Kestrel
      </a>
      <nav aria-label="Site">
        ${link("docs", "Docs")}
        ${link("mcp", "MCP")}
        ${link("code", "Code")}
        ${link("changelog", "Changelog")}
        <a href="https://github.com/adeyemiadekunle/kestrel">GitHub</a>
      </nav>
      <a class="action" href="../#install">Install</a>
    </header>
    <main class="page">
      <nav class="sections" aria-label="On this page">
        ${sections.map(({ id, title }) => `<a href="#${id}">${title}</a>`).join("\n        ")}
      </nav>
      <article>
        <h1>${title}</h1>
        ${body}
      </article>
    </main>
    <footer id="credit">
      <span>Developed by Kunemi Technology Limited</span>
      <span>${link("privacy", "Privacy")} <a href="https://kunemi.com">kunemi.com</a></span>
    </footer>
    <script type="module" src="/site/page.ts"></script>
  </body>
</html>
`;
}

/** Fills in the start page: the drawing, the numbers and the news of the last release. */
export function home(page: string): string {
  const { sizeMiB, startMs, measuredOn } = JSON.parse(readFileSync(resolve(ROOT, "release.json"), "utf8"));
  return page
    .replace("<!-- bird -->", () => readFileSync(resolve(HERE, "bird.svg"), "utf8").trim())
    .replace("<!-- size -->", `${sizeMiB} MiB`)
    .replace("<!-- start -->", `${startMs} milliseconds, measured on an ${measuredOn.split(", ").pop()}`)
    .replace("<!-- news -->", () => (existsSync(CHANGELOG) ? news(PAGES.changelog.markdown()) : ""));
}

/** The introduction of the newest release, and the names of its first new features. */
function news(changelog: string): string {
  const [, version, , rest] = /^## ([\d.]+), (\S+)\n([^]*?)(?=^## |$(?![^]))/m.exec(changelog)!;
  const added = part(`${rest}\n### End\n`, "### Added", "### End").split(/^### (?!Added)/m)[0];
  const names = [...added.matchAll(/^- (?=.*\*\*)(.*?\*\*.*?\*\*)/gm)].slice(0, 6);
  const introduction = rest.trim().startsWith("#") ? "" : rest.trim().split("\n\n")[0];
  const list = names.map(([, name]) => `- ${name.replaceAll("**", "").replace(/\.$/, "")}`).join("\n");
  return `<section class="part">
        <h2>New in ${version}</h2>
        <div>
          ${render(`${introduction}\n\n${list}`).body}
          <p><a href="./changelog/">Everything that changed</a></p>
        </div>
      </section>`;
}

/** Adds the pages above to the site. Outside of Kestrel's repository there is only the demo. */
export function site(): Plugin {
  const files = new Map(Object.keys(PAGES).map((path) => [resolve(ROOT, path, "index.html"), path]));
  const available = existsSync(CHANGELOG);
  return {
    name: "kestrel-site",
    transformIndexHtml: { order: "pre", handler: home },
    config: () => ({
      build: { rolldownOptions: { input: [resolve(ROOT, "index.html"), ...(available ? files.keys() : [])] } },
    }),
    resolveId: (id) => (files.has(id) ? id : undefined),
    load(id) {
      const path = files.get(id);
      return path && html(path);
    },
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const path = /^\/([a-z]+)\/?(?:\?|$)/.exec(req.url ?? "")?.[1] ?? "";
        if (!available || !Object.hasOwn(PAGES, path)) return next();
        if (!req.url!.startsWith(`/${path}/`)) return void res.writeHead(302, { location: `/${path}/` }).end();
        server.transformIndexHtml(`/${path}/index.html`, html(path)).then((page) => {
          res.setHeader("content-type", "text/html; charset=utf-8");
          res.end(page);
        }, next);
      });
    },
  };
}
