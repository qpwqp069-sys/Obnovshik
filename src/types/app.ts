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
}

export type InstallStage =
  | "queued"
  | "downloading"
  | "installing"
  | "uninstalling"
  | "completed"
  | "failed";

export interface InstallProgressEvent {
  app_id: string;
  stage: InstallStage;
  downloaded_bytes: number;
  total_bytes: number | null;
  percent: number | null;
  message: string | null;
}

export interface AppTaskState {
  stage: InstallStage;
  downloadedBytes: number;
  totalBytes: number | null;
  percent: number | null;
  statusMessage: string | null;
  errorMessage: string | null;
}

export type FilterTab = "all" | "installed" | "updates";

export interface SuccessToastItem {
  id: number;
  message: string;
  isClosing: boolean;
}

export interface ExportedLogFileDto {
  file_name: string;
  file_path: string;
}
