"use client";
// `@vitral-dev/auth-ui/react`: forms, provider and slots. Every form runs in the browser and
// calls an `AuthClient`; the app does the navigation.
export {
  AuthUIProvider,
  FORM_NAMES,
  PART_ELEMENTS,
  useAuthClient,
  useAuthUIContext,
  type AuthUIClassNames,
  type AuthUIContextValue,
  type AuthUIPart,
  type AuthUIProviderProps,
  type ClaudeButtonTheme,
  type FormName,
  type PartElement,
  type RenderError,
} from "./context";
export {
  htmlAuthUI,
  type AlertSlotProps,
  type AuthUIComponents,
  type ButtonSlotProps,
  type ButtonVariant,
  type DividerSlotProps,
  type FieldSlotProps,
  type FormSlotProps,
  type InputSlotProps,
  type NoticeSlotProps,
  type PartProps,
  type SelectOption,
  type SelectSlotProps,
} from "./slots";
export type { BaseFormProps } from "./kit";
export {
  PasswordResetForm,
  PasswordResetRequestForm,
  SignInForm,
  SignUpForm,
  VerifyEmailForm,
  type PasswordResetFormProps,
  type PasswordResetRequestFormProps,
  type SignInFormProps,
  type SignUpFormProps,
  type VerifyEmailFormProps,
} from "./password";
export { EmailSignInForm, MagicLinkCallback, type EmailSignInFormProps, type MagicLinkCallbackProps } from "./email";
export { TwoFactorForm, type TwoFactorFormProps } from "./mfa";
export {
  OAuthButtons,
  OAuthCallback,
  SignOutButton,
  type OAuthButtonsProps,
  type OAuthCallbackProps,
  type SignOutButtonProps,
} from "./oauth";
export { SignInFlow, SignUpFlow, type FlowShow, type SignInFlowProps, type SignUpFlowProps } from "./flows";
export {
  AccountProvider,
  useAccount,
  type AccountProviderProps,
  type AccountScreenProps,
  type AccountState,
  type Resource,
} from "./account-state";
export {
  AccountProfile,
  ChangePasswordForm,
  SessionsList,
  type ChangePasswordFormProps,
  type SessionsListProps,
} from "./account";
export { PasskeySettings, type PasskeySettingsProps } from "./passkeys";
export { SecuritySettings, type SecuritySettingsProps } from "./security";
export { StepUpForm, type StepUpFormProps } from "./step-up";
export { TotpSettings, type TotpSettingsProps } from "./totp";
