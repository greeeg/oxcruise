import { defineConfig } from "vocs/config";
import { rulesSidebar } from "./src/rules-sidebar.generated.ts";

const repo = "https://github.com/greeeg/oxcruise";
const baseUrl = "https://oxcruise.dev";
const siteDescription =
  "Fast, zero-config architecture rules, unused code detection, and interactive dependency graph visualization for JavaScript and TypeScript. Built on oxc.";

export default defineConfig({
  title: "Oxcruise",
  description: siteDescription,
  logoUrl: { light: "/logo-light.png", dark: "/logo-dark.png" },
  iconUrl: "/icon.png",
  ogImageUrl: `${baseUrl}/og.jpg`,
  head(path, { frontmatter }) {
    const isHome = path === "/";
    const description =
      "Fast, zero-config architecture rules, unused code detection, and interactive dependency graph visualization for JavaScript and TypeScript. Built on oxc.";
    const ogImageAlt =
      "Oxcruise – Architecture rules, unused code detection, and graph visualization for JS/TS";
    const rawTitle = frontmatter?.title;
    const socialTitle =
      rawTitle && !rawTitle.includes("Oxcruise")
        ? `${rawTitle} – Oxcruise`
        : (rawTitle ?? "Oxcruise");

    return {
      link: [{ rel: "apple-touch-icon", href: "/apple-touch-icon.png" }],
      meta: {
        ogLocale: "en_US",
        ogTitle: socialTitle,
        ogImageWidth: 1200,
        ogImageHeight: 630,
        ogImageType: "image/jpeg",
        ogImageAlt,
        twitterTitle: socialTitle,
        twitterImageAlt: ogImageAlt,
        themeColor: "#19478e",
      },
      ...(isHome
        ? {
            script: [
              {
                type: "application/ld+json",
                innerHTML: JSON.stringify({
                  "@context": "https://schema.org",
                  "@type": "SoftwareApplication",
                  name: "Oxcruise",
                  applicationCategory: "DeveloperApplication",
                  operatingSystem: "Linux, macOS, Windows",
                  url: "https://oxcruise.dev",
                  image: "https://oxcruise.dev/og.jpg",
                  description,
                  softwareRequirements: "Node.js 22.22.2 or later",
                  license: "https://opensource.org/licenses/MIT",
                  sameAs: [
                    "https://github.com/greeeg/oxcruise",
                    "https://www.npmjs.com/package/oxcruise",
                  ],
                  offers: {
                    "@type": "Offer",
                    price: "0",
                    priceCurrency: "USD",
                  },
                }),
              },
            ],
          }
        : {}),
    };
  },
  accentColor: "light-dark(#19478e, #5897e2)",
  baseUrl,
  renderStrategy: "full-static",
  checkDeadlinks: true,
  socials: [{ icon: "github", link: repo }],
  editLink: {
    link: `${repo}/edit/master/website/src/pages/:path`,
    text: "Edit this page on GitHub",
  },
  topNav: [
    { text: "Guide", link: "/guide/quickstart" },
    { text: "Reference", link: "/reference/rules" },
    { text: "GitHub", link: repo, external: true },
  ],
  sidebar: [
    {
      text: "Overview",
      link: "/",
    },
    {
      text: "Configure and integrate",
      items: [
        { text: "Quickstart", link: "/guide/quickstart" },
        { text: "Configuration", link: "/guide/configuration" },
        { text: "Monorepos and nested configs", link: "/guide/monorepos" },
      ],
    },
    {
      text: "Features",
      items: [
        { text: "Rules and categories", link: "/features/rules-and-categories" },
        { text: "Automatic fixes", link: "/features/automatic-fixes" },
        { text: "Ignore code", link: "/features/ignore" },
        { text: "Output formats", link: "/features/output-formats" },
        { text: "Visualize the graph", link: "/features/visualize" },
        { text: "Languages", link: "/features/languages" },
        { text: "JS plugins", link: "/features/js-plugins" },
        { text: "Programmatic API", link: "/features/programmatic-api" },
        { text: "Performance", link: "/features/performance" },
      ],
    },
    {
      text: "Compare",
      items: [
        { text: "dependency-cruiser", link: "/compare/dependency-cruiser" },
        { text: "Knip", link: "/compare/knip" },
        { text: "Fallow", link: "/compare/fallow" },
      ],
    },
    {
      text: "Reference",
      items: [
        { text: "CLI", link: "/reference/cli" },
        { text: "Config", link: "/reference/config" },
        {
          text: "Rules",
          link: "/reference/rules",
          collapsed: true,
          items: rulesSidebar,
        },
      ],
    },
  ],
});
