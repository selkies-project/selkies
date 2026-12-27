import defaultMdxComponents from 'fumadocs-ui/mdx';
import * as Python from 'fumadocs-python/components';
import type { MDXComponents } from 'mdx/types';
import type { ComponentProps, ReactNode } from 'react';

/*
 * fumadocs-python's own PySourceCode hands Base UI's client-side Collapsible a
 * function-valued className from a Server Component, which React rejects when
 * prerendering the static export. A plain <details> needs no client boundary.
 */
function PySourceCode({ children }: { children: ReactNode }) {
  return (
    <details className="my-6 rounded-lg border bg-fd-secondary">
      <summary className="cursor-pointer select-none px-3 py-2 text-sm font-medium text-fd-secondary-foreground">
        Source Code
      </summary>
      <div className="prose-no-margin px-3 pb-3">{children}</div>
    </details>
  );
}

/*
 * A picture on another host, a badge of the README's, is left to the browser:
 * next/image asks for a size, which the build would have to fetch. One of the
 * site's own has it from its file.
 */
function Picture(props: ComponentProps<typeof defaultMdxComponents.img>) {
  if (typeof props.src !== 'string' || !/^https?:/i.test(props.src)) return <defaultMdxComponents.img {...props} />;
  return <img {...props} src={props.src} alt={props.alt} loading="lazy" decoding="async" className={`rounded-lg ${props.className ?? ''}`} />;
}

// createPythonComponents makes the components for a custom highlighter; it is
// not a component itself.
const { createPythonComponents: _, ...PythonComponents } = Python;

export function getMDXComponents(components?: MDXComponents) {
  return {
    ...defaultMdxComponents,
    img: Picture,
    // PyFunction/PyAttribute/... and Tabs, used by the reference pages
    // scripts/generate-python-docs.ts generates for a release whose server
    // is Python.
    ...PythonComponents,
    PySourceCode,
    ...components,
  } satisfies MDXComponents;
}

export const useMDXComponents = getMDXComponents;

declare global {
  type MDXProvidedComponents = ReturnType<typeof getMDXComponents>;
}
