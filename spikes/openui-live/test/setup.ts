// Preload for `bun test` (bunfig.toml). client/react.tsx, from the engine repository, imports "react",
// and from client/ there is no node_modules. Bun gives a plugin no say over how a bare import (or the
// automatic JSX runtime) is resolved from there, so this loads that one file itself, with classic JSX
// and its React imports pointing at this folder's copy. vite.config.ts (`dedupe`) and tsconfig.json
// (`paths`) do the same for the build and the types.
import { plugin } from "bun";

plugin({
  name: "engine-client-react",
  setup(build) {
    build.onLoad({ filter: /\/client\/react\.tsx$/ }, async (args) => {
      const react = Bun.resolveSync("react", import.meta.dir);
      const transpiler = new Bun.Transpiler({
        loader: "tsx",
        tsconfig: { compilerOptions: { jsx: "react", jsxFactory: "__jsx", jsxFragmentFactory: "__Fragment" } },
      });
      const js = transpiler.transformSync(await Bun.file(args.path).text());
      const contents = `import { createElement as __jsx, Fragment as __Fragment } from "${react}";\n${js.replace(/from "react"/g, `from "${react}"`)}`;
      return { contents, loader: "js" };
    });
  },
});
