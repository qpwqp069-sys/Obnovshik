export type UpdateStatus =
  | "not_installed"
  | "unchecked"
  | "up_to_date"
  | "update_available"
  | "error";

export type InstallMode = "silent" | "interactive" | "download";

export interface AppStatusDto {
  id: string;
  name: string;
  category: string;
  description: string;
  source_label: string;
  homepage_url: string;
  repo: string;
  process_name: string;
  install_mode: InstallMode;
  is_interactive_installer: boolean;
  can_uninstall: boolean;
  installed_version: string | null;
  latest_version: string | null;
  latest_tag: string | null;
  registry_source: string | null;
  download_file_path: string | null;
  status: UpdateStatus;
  error_message: string | null;
  is_secret: boolean;
}

export type InstallStage =
  | "queued"
  | "downloading"
  | "installing"
  | "uninstalling"
  | "completed"
  | "cancelled"
  | "failed";

export interface InstallProgressEvent {
  app_id: string;
  stage: InstallStage;
  downloaded_bytes: number;
  total_bytes: number | null;
  percent: number | null;
  message: string | null;
  fallback_tag: string | null;
  fallback_version: string | null;
}

export interface InstallFailurePayload {
  message: string;
  fallback_tag?: string | null;
  fallback_version?: string | null;
  cancelled?: boolean;
}

export interface AppTaskState {
  stage: InstallStage;
  downloadedBytes: number;
  totalBytes: number | null;
  percent: number | null;
  statusMessage: string | null;
  errorMessage: string | null;
  fallbackTag: string | null;
  fallbackVersion: string | null;
}

export type FilterTab = "all" | "installed" | "updates" | "secret";

export type ToastVariant = "success" | "neutral";

export interface ToastItem {
  id: number;
  message: string;
  variant: ToastVariant;
  isClosing: boolean;
}

export type CloseBehavior = "exit" | "minimize_to_tray";
export type TrayCompletionBehavior = "notify_only" | "notify_and_exit";

export interface AppSettings {
  auto_check_updates: boolean;
  close_behavior: CloseBehavior;
  tray_completion_behavior: TrayCompletionBehavior;
  activated_promos: string[];
  secret_notice_seen: boolean;
}

export type PromoRedeemStatus = "activated" | "already_activated" | "invalid";

export interface PromoRedeemResult {
  status: PromoRedeemStatus;
  message: string;
  settings: AppSettings;
}

export interface SelfUpdateCheckDto {
  current_version: string;
  has_update: boolean;
  latest_version: string | null;
  latest_tag: string | null;
  release_url: string;
  release_notes: string;
  has_installer_asset: boolean;
  asset_name: string | null;
}

export type SelfUpdateStage = "downloading" | "launching" | "cancelled" | "failed";

export interface SelfUpdateProgressEvent {
  stage: SelfUpdateStage;
  downloaded_bytes: number;
  total_bytes: number | null;
  percent: number | null;
  message: string | null;
}

export interface SelfUpdateTaskState {
  stage: SelfUpdateStage;
  downloadedBytes: number;
  totalBytes: number | null;
  percent: number | null;
  message: string | null;
}

export interface ExportedLogFileDto {
  file_name: string;
  file_path: string;
}

export interface ReleaseNotesDto {
  app_id: string;
  version: string;
  body_markdown: string;
  release_url: string;
  is_empty: boolean;
}

export interface ReleaseNotesState {
  status: "loading" | "loaded" | "error";
  versionKey: string;
  data?: ReleaseNotesDto;
  errorMessage?: string;
}
