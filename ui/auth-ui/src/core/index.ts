// `@vitral-dev/auth-ui/core`: types, error codes, capabilities and the translator. No React.
export {
  fail,
  mfaChallenge,
  ok,
  opaqueHandle,
  pendingCode,
  pendingLink,
  type AuthClient,
  type AuthResult,
  type CompleteEmailSignInInput,
  type MfaChallenge,
  type Pending,
  type PendingCode,
  type ResetPasswordInput,
  type SignInOutcome,
  type SignUpOutcome,
} from "./client";
export { PROVIDERS, TOTP_CODE_LENGTH, type AuthCapabilities, type Provider } from "./capabilities";
export { AUTH_ERROR_CODES, FIELD_OF_ERROR, authError, isAuthErrorCode, type AuthError, type AuthErrorCode } from "./errors";
export {
  BUNDLED_MESSAGES,
  DEFAULT_LOCALE,
  createTranslator,
  errorMessage,
  interpolate,
  mergeMessages,
  type Messages,
  type Translate,
  type TranslateVars,
} from "./i18n";
