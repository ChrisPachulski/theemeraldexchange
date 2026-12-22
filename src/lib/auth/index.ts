// Public auth surface. Everything the app imports from `lib/auth` lands here,
// so the split below (context/provider, session reconcile, per-provider
// flows, admin allowlist API) stays an internal concern.
export { AuthProvider, useAuth } from './AuthProvider'
export { deniedMessage, inviteCodeError } from './messages'
export {
  fetchSetupStatus,
  passwordError,
  postJson,
  useSetupStatus,
  usernameError,
  PASSWORD_MIN,
  USERNAME_RULE,
  type SetupStatus,
} from './setupStatus'
export {
  authModeFromUser,
  type ActiveSignIn,
  type AuthMode,
  type AuthUser,
  type Role,
  type SessionState,
} from './types'
export {
  createInvite,
  listInvites,
  listMembers,
  listPolicies,
  revokeInvite,
  revokeMember,
  setPolicy,
  type CreatedInvite,
  type InviteStatus,
  type InviteView,
  type MemberView,
} from './admin'
