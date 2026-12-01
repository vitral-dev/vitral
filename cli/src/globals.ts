// The engine's `dir` loader concatenates the top-level scene files into one global scope, so a
// file could call a function another file declares without importing it. In the bundle each file
// is a module: that name is undefined at run time (a `ReferenceError` when the handler runs, not
// when the bundle loads). This finds the likely cases so `vitral dev` can warn. A text heuristic.

export interface SourceFile {
  /** Path as shown to the user. */
  file: string;
  source: string;
}

export interface SharedGlobal {
  name: string;
  /** Where it is declared at top level. */
  declaredIn: string;
  /** The file that uses it without declaring or importing it. */
  usedIn: string;
  line: number;
}

const DECLARATION =
  /^(?:export\s+)?(?:(?:async\s+)?function\s*\*?\s*([A-Za-z_$][\w$]*)|(?:const|let|var|class)\s+([A-Za-z_$][\w$]*))/gm;

/** Blanks comments and string/template literals, keeping offsets and line breaks. */
function code(source: string): string {
  return source.replace(
    /\/\*[\s\S]*?\*\/|\/\/[^\n]*|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|`(?:\\[\s\S]|[^`\\])*`/g,
    (match) => match.replace(/[^\n]/g, " "),
  );
}

function declared(text: string): Set<string> {
  const names = new Set<string>();
  for (const match of text.matchAll(DECLARATION)) {
    const name = match[1] ?? match[2];
    if (name !== undefined) names.add(name);
  }
  return names;
}

function escape(name: string): string {
  return name.replace(/\$/g, "\\$");
}

/**
 * Top-level names declared in one entry file and used in another entry file that neither declares
 * nor imports them. One result per (name, using file), at the first use.
 */
export function sharedGlobals(entries: readonly SourceFile[]): SharedGlobal[] {
  const scanned = entries.map((entry) => {
    const text = code(entry.source);
    return { ...entry, text, names: declared(text) };
  });
  const out: SharedGlobal[] = [];
  for (const owner of scanned) {
    for (const name of owner.names) {
      for (const user of scanned) {
        if (user === owner || user.names.has(name)) continue;
        const use = new RegExp(`(?<![\\w$.])${escape(name)}(?![\\w$])`).exec(user.text);
        if (use === null) continue;
        // Imported by name (import { name } / import name / * as name) or a local binding.
        const imported = new RegExp(`\\bimport\\b[^;]*?(?<![\\w$])${escape(name)}(?![\\w$])[^;]*?\\bfrom\\b`).test(user.text);
        if (imported) continue;
        const line = user.text.slice(0, use.index).split("\n").length;
        out.push({ name, declaredIn: owner.file, usedIn: user.file, line });
      }
    }
  }
  return out;
}

export function formatSharedGlobal(found: SharedGlobal): string {
  return (
    `${found.usedIn}:${found.line}: "${found.name}" is declared at top level in ${found.declaredIn} ` +
    "but not imported here. In the bundle each file is a module, so it is undefined at run time: " +
    `export it from ${found.declaredIn} and import it.`
  );
}
