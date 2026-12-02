// `@vitral-dev/cli/config`: what a project's `vitral.config.ts` and a component package's
// `./component` entry import. Built to dist/config.js (+ config.d.ts). It has no imports at all, so
// the CLI can bundle it into the project's config and a component package can import it at run time.
//
//   // vitral.config.ts (project root)
//   import { defineProject } from "@vitral-dev/cli/config";
//   import hello from "@acme/hello/component";
//   export default defineProject({ components: [hello()] });
//
//   // component.js of the package @acme/hello (its "./component" export)
//   import { defineComponent } from "@vitral-dev/cli/config";
//   export default defineComponent({
//     manifest: new URL("./vitral.component.json", import.meta.url),
//     entry: new URL("./server.ts", import.meta.url),
//   });
//
// `import.meta.url` is what lets the CLI find the package wherever the package manager put it
// (hoisted, nested, symlinked by a workspace): the descriptor carries absolute file locations, not
// package names to resolve again.

/** Marks a value built by `defineComponent`'s factory. */
export const COMPONENT_KIND = "vitral.component";

/** Marks a value built by `defineProject`. */
export const PROJECT_KIND = "vitral.project";

/**
 * A file location: a `file:` URL (usually `new URL("./x", import.meta.url)`), its text, or an
 * absolute path. Typed structurally so these declarations need neither the DOM nor Node types.
 */
export type FileLocation = { readonly href: string } | string;

/** What a component package passes to `defineComponent`. */
export interface ComponentSpec {
  /** The package's `vitral.component.json`. Its directory is the package root. */
  manifest: FileLocation;
  /** The server entry the CLI bundles into the component's own unit (`.ts` or `.js`). */
  entry: FileLocation;
  /**
   * The installation options the factory accepts (`orgs({ hooks: … })`). When given, any other key
   * is an error when the project calls the factory. When absent, options are carried unchecked.
   */
  optionKeys?: readonly string[];
}

/**
 * One installed component, as a project lists it in `defineProject({ components })`. A plain
 * object: the CLI reads the manifest and bundles the entry from these locations.
 */
export interface ComponentDescriptor<Options extends object = Record<string, unknown>> {
  kind: typeof COMPONENT_KIND;
  /** `file:` URL of `vitral.component.json`. */
  manifest: string;
  /** `file:` URL of the server entry. */
  entry: string;
  /**
   * The installation options as the project passed them: plain JSON data (integers only, no NUL,
   * no `__proto__` key, at most 64 levels of nesting and 64 KiB of JSON). The CLI sends them as the
   * unit's `options` (the engine reads `options.hooks`) and inlines them in the component's bundle
   * as `__VITRAL_OPTIONS__`. They are stored with the deployment in clear: never put a secret in
   * them (use an environment variable).
   */
  options: Options;
}

/** What a component package's `./component` entry exports by default. */
export type ComponentFactory<Options extends object = Record<string, unknown>> = (
  options?: Options,
) => ComponentDescriptor<Options>;

/** What `vitral.config.ts` passes to `defineProject`. */
export interface ProjectSpec {
  /** Installed components, in deploy order (each becomes one unit before the app). */
  components?: readonly ComponentDescriptor<object>[];
}

export interface Project {
  kind: typeof PROJECT_KIND;
  components: ComponentDescriptor<object>[];
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/** A `file:` URL text for `location`. Throws on anything that is not a local file. */
function fileUrl(location: FileLocation, what: string): string {
  if (location !== null && typeof location === "object" && typeof location.href === "string") {
    location = location.href;
    if (!location.startsWith("file:")) throw new Error(`defineComponent: ${what} must be a file: URL, got ${location}`);
  }
  if (typeof location !== "string" || location === "") {
    throw new Error(`defineComponent: ${what} must be a URL or an absolute path`);
  }
  if (location.startsWith("file:")) return new URL(location).href;
  // An absolute POSIX path or a Windows drive path.
  if (location.startsWith("/") || /^[A-Za-z]:[\\/]/.test(location)) {
    const posix = location.replace(/\\/g, "/");
    const url = new URL("file://");
    url.pathname = posix.startsWith("/") ? posix : `/${posix}`;
    return url.href;
  }
  throw new Error(
    `defineComponent: ${what} must be a file: URL or an absolute path, got ${JSON.stringify(location)} ` +
      '(use new URL("./file", import.meta.url))',
  );
}

/**
 * Builds a component package's factory. The package default-exports the result from its
 * `./component` entry; the project calls it in `vitral.config.ts`.
 */
export function defineComponent<Options extends object = Record<string, unknown>>(
  spec: ComponentSpec,
): ComponentFactory<Options> {
  if (!isRecord(spec)) throw new Error("defineComponent: expected { manifest, entry }");
  const manifest = fileUrl(spec.manifest, "manifest");
  const entry = fileUrl(spec.entry, "entry");
  const allowed = spec.optionKeys === undefined ? undefined : [...spec.optionKeys];
  if (allowed !== undefined && !allowed.every((key) => typeof key === "string")) {
    throw new Error("defineComponent: optionKeys must be a list of strings");
  }
  return (options?: Options) => {
    if (options !== undefined && !isRecord(options)) {
      throw new Error(`component options must be an object (component ${manifest})`);
    }
    const given = (options ?? {}) as Options;
    if (allowed !== undefined) {
      const unknown = Object.keys(given).filter((key) => !allowed.includes(key));
      if (unknown.length > 0) {
        throw new Error(
          `unknown component option${unknown.length === 1 ? "" : "s"} ${unknown.map((k) => JSON.stringify(k)).join(", ")} ` +
            `(accepted: ${allowed.length === 0 ? "none" : allowed.join(", ")}; component ${manifest})`,
        );
      }
    }
    return { kind: COMPONENT_KIND, manifest, entry, options: given };
  };
}

/** Whether `value` is a descriptor built by a `defineComponent` factory (from any CLI version). */
export function isComponentDescriptor(value: unknown): value is ComponentDescriptor<object> {
  return (
    isRecord(value) &&
    value.kind === COMPONENT_KIND &&
    typeof value.manifest === "string" &&
    typeof value.entry === "string" &&
    isRecord(value.options)
  );
}

/** Validates the project configuration. The default export of `vitral.config.ts`. */
export function defineProject(spec: ProjectSpec): Project {
  if (!isRecord(spec)) throw new Error("defineProject: expected an object ({ components: [...] })");
  const unknown = Object.keys(spec).filter((key) => key !== "components" && key !== "kind");
  if (unknown.length > 0) {
    throw new Error(`defineProject: unknown key${unknown.length === 1 ? "" : "s"} ${unknown.map((k) => JSON.stringify(k)).join(", ")} (accepted: components)`);
  }
  if ("kind" in spec && (spec as { kind?: unknown }).kind !== PROJECT_KIND) {
    throw new Error('defineProject: unknown key "kind" (accepted: components)');
  }
  const list: unknown = spec.components ?? [];
  if (!Array.isArray(list)) throw new Error("defineProject: components must be a list");
  const components = list.map((item: unknown, i): ComponentDescriptor<object> => {
    if (typeof item === "function") {
      throw new Error(`defineProject: components[${i}] is a factory; call it (components: [hello()])`);
    }
    if (!isComponentDescriptor(item)) {
      throw new Error(
        `defineProject: components[${i}] is not a component (import the package's "./component" entry and call it)`,
      );
    }
    return { kind: COMPONENT_KIND, manifest: item.manifest, entry: item.entry, options: item.options };
  });
  // Two descriptors of the same package are caught here; two packages with the same component
  // name are caught by the CLI once it has read their manifests.
  const seen = new Set<string>();
  for (const component of components) {
    if (seen.has(component.manifest)) {
      throw new Error(`defineProject: the component at ${component.manifest} is listed twice`);
    }
    seen.add(component.manifest);
  }
  return { kind: PROJECT_KIND, components };
}
