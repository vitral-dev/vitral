/**
 * The open (self-host) edition: the modules this package registers.
 *
 * Today that is the data browser (home, first in the navigation), logs, and
 * env vars. Other open capabilities (`OSS_CAPABILITY_IDS`) are added here as
 * their screens land. Another host builds its console from `ossModules()`
 * plus its own modules:
 *
 *     createConsole({ modules: [...ossModules(), myModule] })
 */

import { createConsole, type ConsoleDefinition, type ConsoleModule } from "./registry";
import { dataBrowserModule, type DataBrowserPageOptions } from "./ui/pages/data-browser";
import { envModule, type EnvPageOptions } from "./ui/pages/env";
import { logsModule, type LogsPageOptions } from "./ui/pages/logs";

export interface OssModuleOptions {
  dataBrowser?: DataBrowserPageOptions;
  logs?: LogsPageOptions;
  env?: EnvPageOptions;
}

export function ossModules(options: OssModuleOptions = {}): ConsoleModule[] {
  return [dataBrowserModule(options.dataBrowser), logsModule(options.logs), envModule(options.env)];
}

export function createOssConsole(options: OssModuleOptions = {}): ConsoleDefinition {
  return createConsole({ modules: ossModules(options) });
}
