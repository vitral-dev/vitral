/// <reference types="vite/client" />

interface ImportMetaEnv {
  readonly VITE_GENUI_MODE?: string;
  readonly VITE_VITRAL_URL?: string;
  readonly VITE_VITRAL_TENANT_ID?: string;
  readonly VITE_VITRAL_DEV_TOKEN?: string;
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
}
