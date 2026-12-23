export type Target = "workbuddy" | "dsh";

export type ModelStatus =
  | "available"
  | "chat_only"
  | "pending"
  | "checking"
  | "unavailable";

export type ThemeChoice = "system" | "light" | "dark";

export interface Model {
  id: string;
  name: string;
  context: number | null;
  input: number | null;
  output: number | null;
  images: boolean;
  toolcall: boolean;
  reasoning: boolean;
  chat_only: boolean;
  status: ModelStatus;
  timing: string | null;
  /** Why the latest probe failed; absent for usable models. */
  category: string | null;
}

export interface AppStatus {
  phase: string;
  message: string;
  endpoint: string;
  opencode_version: string | null;
  runtime_path: string | null;
  models: Model[];
  available_models: string[];
  excluded_models: string[];
  target: Target;
  models_file: string | null;
  dsh_home: string;
  dsh_profiles: string[];
  probe_running: boolean;
  use_system_proxy: boolean;
  sync_message: string | null;
  native_rejections: number;
  last_native_tool: string | null;
  last_permission_error: string | null;
  last_handoff_status: string | null;
  last_event_type: string | null;
  active_sessions: number;
  retry_state: string | null;
  last_event_error: string | null;
  last_event_at: string | null;
  updated_at: string;
}

export interface ImportResult {
  changed: boolean;
  count: number;
  target: string;
  profiles?: number;
}
