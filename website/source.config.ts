import { nodeTypes } from '@mdx-js/mdx';
import { defineConfig } from 'fumadocs-mdx/config';
import rehypeRaw from 'rehype-raw';
import { remarkDocsCompat, remarkSiteImages } from './lib/remark-docs-compat';

export default defineConfig({
  mdxOptions: {
    remarkPlugins: (plugins) => [remarkDocsCompat, ...plugins, remarkSiteImages],
    // Images are served from public/ by address (`remarkSiteImages`), not imported.
    // The size of one on another host is not asked for (components/mdx.tsx): a
    // badge that does not answer would end the build.
    remarkImageOptions: { useImport: false, external: false },
    // Pages are plain Markdown, where inline HTML is a string rather than a
    // component. Without this the `<details>` blocks the FAQ is built from,
    // and everything inside them, are dropped from the page.
    remarkRehypeOptions: { allowDangerousHtml: true },
    rehypePlugins: (plugins) => [[rehypeRaw, { passThrough: nodeTypes }], ...plugins],
  },
});
