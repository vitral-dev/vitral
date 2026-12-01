/**
 * The open (self-host) edition: the modules this package registers.
 *
 * Today that is the data browser (home, first in the navigation), logs,
 * env vars, keys, SQL readers, and metrics. Other open capabilities
 * (`OSS_CAPABILITY_IDS`) are added here as their screens land. Another host
 * builds its console from `ossModules()` plus its own modules:
 *
 *     createConsole({ modules: [...ossModules(), myModule] })
 */

import { createConsole, type ConsoleDefinition, type ConsoleModule } from "./registry";
import { dataBrowserModule, type DataBrowserPageOptions } from "./ui/pages/data-browser";
import { envModule, type EnvPageOptions } from "./ui/pages/env";
import { keysModule, type KeysPageOptions } from "./ui/pages/keys";
import { logsModule, type LogsPageOptions } from "./ui/pages/logs";
import { metricsModule, type MetricsPageOptions } from "./ui/pages/metrics";
import { sqlReadersModule, type SqlReadersPageOptions } from "./ui/pages/sql-readers";

export interface OssModuleOptions {
  dataBrowser?: DataBrowserPageOptions;
  logs?: LogsPageOptions;
  env?: EnvPageOptions;
  keys?: KeysPageOptions;
  sqlReaders?: SqlReadersPageOptions;
  metrics?: MetricsPageOptions;
}

export function ossModules(options: OssModuleOptions = {}): ConsoleModule[] {
  return [
    dataBrowserModule(options.dataBrowser),
    logsModule(options.logs),
    envModule(options.env),
    keysModule(options.keys),
    sqlReadersModule(options.sqlReaders),
    metricsModule(options.metrics),
  ];
}

export function createOssConsole(options: OssModuleOptions = {}): ConsoleDefinition {
  return createConsole({ modules: ossModules(options) });
}
