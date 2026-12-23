import { invoke } from "@tauri-apps/api/core";
import type { AppStatus, ImportResult, Target } from "./types";

export const api = {
  getState: () => invoke<AppStatus>("get_state"),
  getForwardSecret: () => invoke<string>("get_forward_secret"),
  refreshModels: () => invoke<AppStatus>("refresh_models"),
  probeModels: (model?: string) =>
    invoke<AppStatus>("probe_models", { model: model ?? null }),
  selectModel: (model: string, selected: boolean) =>
    invoke<AppStatus>("select_model", { model, selected }),
  importModels: (modelsFile: string | null) =>
    invoke<ImportResult>("import_models", { modelsFile }),
  setTarget: (target: Target) => invoke<AppStatus>("set_target", { target }),
  setSystemProxy: (enabled: boolean) =>
    invoke<AppStatus>("set_system_proxy", { enabled }),
  restartService: () => invoke<AppStatus>("restart_service"),
};

export function errorMessage(error: unknown): string {
  if (typeof error === "string") return error;
  if (error && typeof error === "object") {
    const value = error as { message?: unknown; code?: unknown };
    if (typeof value.message === "string") return value.message;
    if (typeof value.code === "string") return value.code;
  }
  try {
    return JSON.stringify(error);
  } catch {
    return String(error);
  }
}