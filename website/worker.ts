type AssetsBinding = {
  fetch(input: RequestInfo | URL, init?: RequestInit): Promise<Response>;
};

type Env = {
  ASSETS: AssetsBinding;
};

const AI_USER_AGENTS = [
  "AI2Bot",
  "anthropic-ai",
  "Bytespider",
  "CCBot",
  "ChatGPT-User",
  "Claude-SearchBot",
  "Claude-User",
  "claude-web",
  "ClaudeBot",
  "cohere-ai",
  "Diffbot",
  "FacebookBot",
  "Google-Extended",
  "GoogleAgent-Mariner",
  "GPTBot",
  "meta-externalagent",
  "MistralAI-User",
  "OAI-SearchBot",
  "omgili",
  "Perplexity-User",
  "PerplexityBot",
  "Timpibot",
];

const PREVIEW_USER_AGENTS = [
  "Bluesky",
  "Discordbot",
  "Embedly",
  "Facebot",
  "facebookexternalhit",
  "Iframely",
  "LinkedInBot",
  "Pinterestbot",
  "Slackbot",
  "Slurp",
  "TelegramBot",
  "Twitterbot",
  "WhatsApp",
];

const SEARCH_USER_AGENTS = [
  "Amazonbot",
  "Applebot",
  "Applebot-Extended",
  "Bingbot",
  "DuckAssistBot",
  "Googlebot",
  "YouBot",
];

const TERMINAL_USER_AGENTS = ["curl/", "HTTPie/", "httpie-go/", "Wget/", "xh/"];

const VARY = "Accept, User-Agent";

function prefersMarkdown(options: {
  accept: string;
  pathname: string;
  userAgent: string;
}): boolean {
  const { accept, pathname, userAgent } = options;
  const matches = (agents: string[]) => agents.some((agent) => userAgent.includes(agent));

  if (matches(PREVIEW_USER_AGENTS)) return false;
  if (pathname.endsWith(".md")) return true;
  if (matches(SEARCH_USER_AGENTS)) return false;

  const ranges = accept.split(",").map((range) => {
    const [type = "", ...parameters] = range.trim().toLowerCase().split(";");
    const weight = parameters
      .map((parameter) => parameter.trim())
      .find((parameter) => /^q\s*=/.test(parameter))
      ?.split("=")[1]
      ?.trim();
    const quality =
      weight === undefined
        ? 1
        : /^(?:0(?:\.\d{0,3})?|1(?:\.0{0,3})?)$/.test(weight)
          ? Number(weight)
          : 0;
    return { quality, type: type.trim() };
  });

  const quality = (type: string): number => {
    for (const match of [type, "text/*", "*/*"]) {
      const matching = ranges.filter((range) => range.type === match);
      if (matching.length > 0) return Math.max(...matching.map((range) => range.quality));
    }
    return 0;
  };

  if (ranges.some((range) => range.type === "text/markdown")) {
    const markdown = quality("text/markdown");
    return markdown > 0 && markdown >= quality("text/html");
  }

  if (matches(AI_USER_AGENTS)) return true;
  if (matches(TERMINAL_USER_AGENTS)) {
    return !ranges.some((range) => range.type === "text/html");
  }

  return false;
}

function resolvePage(pathname: string): string {
  const page = pathname.replace(/\.md$/, "").replace(/\/+$/, "");
  if (page === "" || page === "/index") return "/";
  return page.endsWith("/index") ? page.slice(0, -"/index".length) : page;
}

function markdownPath(pathname: string): string {
  const page = pathname.replace(/\/+$/, "");
  return page === "" ? "/index.md" : `${page}.md`;
}

function markdownResponse(body: BodyInit | null, status: number, canonicalHref?: string): Response {
  const headers: Record<string, string> = {
    "Content-Type": "text/markdown; charset=utf-8",
    Vary: VARY,
  };
  if (canonicalHref) {
    headers["Link"] = `<${canonicalHref}>; rel="canonical"`;
  }
  return new Response(body, { status, headers });
}

async function serveHtml(request: Request, env: Env): Promise<Response> {
  const response = await env.ASSETS.fetch(request);
  const headers = new Headers(response.headers);
  headers.append("Vary", VARY);
  return new Response(response.body, {
    status: response.status,
    statusText: response.statusText,
    headers,
  });
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    if (request.method !== "GET" && request.method !== "HEAD") {
      return env.ASSETS.fetch(request);
    }

    const url = new URL(request.url);
    const { pathname } = url;

    if (pathname.startsWith("/assets/md/")) {
      return env.ASSETS.fetch(request);
    }

    const explicit = pathname.endsWith(".md");

    if (!explicit && pathname.split("/").at(-1)?.includes(".")) {
      return env.ASSETS.fetch(request);
    }

    if (explicit) {
      const direct = await env.ASSETS.fetch(request);
      if (direct.ok) return direct;
    }

    const wantsMarkdown = prefersMarkdown({
      accept: request.headers.get("accept") ?? "",
      pathname,
      userAgent: request.headers.get("user-agent") ?? "",
    });

    if (!wantsMarkdown) {
      return serveHtml(request, env);
    }

    if (!explicit && pathname === "/") {
      const llms = await env.ASSETS.fetch(new Request(new URL("/llms.txt", url.origin), request));
      if (llms.ok) return markdownResponse(llms.body, 200);
      return serveHtml(request, env);
    }

    const target = resolvePage(pathname);
    const assetPath = `/assets/md${markdownPath(target)}`;
    const md = await env.ASSETS.fetch(new Request(new URL(assetPath, url.origin), request));

    if (md.ok) {
      return markdownResponse(md.body, 200, `${url.origin}${target}`);
    }

    if (explicit) {
      return markdownResponse("Not found\n", 404);
    }

    return serveHtml(request, env);
  },
};
