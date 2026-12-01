export type FeatureAvailability = "available" | "partial" | "unavailable";

export interface FeatureCapability {
  status: FeatureAvailability;
  detail?: string | null;
}

export interface PlatformWarning {
  code: string;
  severity: "info" | "warning" | string;
  title: string;
  message: string;
}

export interface PlatformStatus {
  os: string;
  arch: string;
  distro_name?: string | null;
  distro_version?: string | null;
  desktop_env?: string | null;
  session_type: string;
  has_xwayland: boolean;
  tray: FeatureCapability;
  global_hotkeys: FeatureCapability;
  auto_paste: FeatureCapability;
  overlay: FeatureCapability;
  active_app_detection: FeatureCapability;
  warnings: PlatformWarning[];
  log_path?: string | null;
}

export interface LinuxEvdevStatus {
  enabled: boolean;
  active: boolean;
  readable_devices: number;
  permission_denied: boolean;
  detail?: string | null;
}

export interface WaylandPasteAuthResponse {
  authorized: boolean;
  method: string;
  message: string;
}
