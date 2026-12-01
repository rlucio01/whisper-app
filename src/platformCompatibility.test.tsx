import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, waitFor, fireEvent, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import App from "./App";
import Settings from "./Settings";
import type { PlatformStatus } from "./platformTypes";

describe("Linux & Wayland compatibility UI", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("does not display compatibility warning banner on healthy Windows or X11 sessions", async () => {
    const healthyStatus: PlatformStatus = {
      os: "windows",
      arch: "x86_64",
      distro_name: null,
      distro_version: null,
      desktop_env: null,
      session_type: "windows",
      has_xwayland: false,
      tray: { status: "available", detail: null },
      global_hotkeys: { status: "available", detail: null },
      auto_paste: { status: "available", detail: null },
      overlay: { status: "available", detail: null },
      active_app_detection: { status: "available", detail: null },
      warnings: [],
      log_path: null,
    };

    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_app_version") return "1.4.1";
      if (cmd === "get_platform_status") return healthyStatus;
      if (cmd === "get_config") {
        return {
          hotkey: "Ctrl+Super",
          onboarding_completed: true,
          groq_api_key: "gsk_test",
        };
      }
      return null;
    });

    render(<App />);

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("get_platform_status");
    });

    expect(screen.queryByText(/Sessão Linux Wayland/i)).not.toBeInTheDocument();
  });

  it("displays clear Wayland warning banner and allows dismissing it", async () => {
    const waylandStatus: PlatformStatus = {
      os: "linux",
      arch: "x86_64",
      distro_name: "Ubuntu 26.04 LTS",
      distro_version: "26.04",
      desktop_env: "ubuntu:GNOME",
      session_type: "wayland",
      has_xwayland: true,
      tray: { status: "available", detail: null },
      global_hotkeys: {
        status: "partial",
        detail: "Atalhos via XWayland apenas em janelas X11.",
      },
      auto_paste: {
        status: "partial",
        detail: "Texto mantido no clipboard no Wayland.",
      },
      overlay: { status: "partial", detail: "Gerenciado pelo compositor." },
      active_app_detection: { status: "unavailable", detail: "Wayland" },
      warnings: [
        {
          code: "wayland_limitations",
          severity: "info",
          title: "Sessão Linux Wayland detectada",
          message:
            "Seu ambiente gráfico Linux (ubuntu:GNOME) possui limitações de segurança do Wayland.",
        },
      ],
      log_path: "/home/user/.local/share/com.rlucio.whisperapp/app.log",
    };

    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_app_version") return "1.4.1";
      if (cmd === "get_platform_status") return waylandStatus;
      if (cmd === "get_config") {
        return {
          hotkey: "F9",
          onboarding_completed: true,
          groq_api_key: "gsk_test",
        };
      }
      return null;
    });

    render(<App />);

    expect(
      await screen.findByText("Sessão Linux Wayland detectada")
    ).toBeInTheDocument();

    const dismissBtn = screen.getByRole("button", { name: "Dispensar aviso" });
    fireEvent.click(dismissBtn);

    expect(
      screen.queryByText("Sessão Linux Wayland detectada")
    ).not.toBeInTheDocument();
  });

  it("displays informational notice when text-copied-only event is emitted", async () => {
    const handlers: Record<string, (e: { payload: unknown }) => void> = {};
    vi.mocked(listen).mockImplementation(async (event, cb) => {
      handlers[event] = cb as (e: { payload: unknown }) => void;
      return () => {};
    });

    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_app_version") return "1.4.1";
      if (cmd === "get_platform_status") return null;
      if (cmd === "get_config") {
        return {
          hotkey: "F9",
          onboarding_completed: true,
          groq_api_key: "gsk_test",
        };
      }
      return null;
    });

    render(<App />);

    await waitFor(() => {
      expect(handlers["text-copied-only"]).toBeDefined();
    });

    act(() => {
      handlers["text-copied-only"]({
        payload: "Texto copiado para a área de transferência. No Wayland, cole com Ctrl+V.",
      });
    });

    expect(
      await screen.findByText(
        "Texto copiado para a área de transferência. No Wayland, cole com Ctrl+V."
      )
    ).toBeInTheDocument();
  });

  it("exposes Linux Wayland integration controls and evdev toggle in Settings hotkeys tab", async () => {
    const waylandStatus: PlatformStatus = {
      os: "linux",
      arch: "x86_64",
      distro_name: "Ubuntu 26.04 LTS",
      distro_version: "26.04",
      desktop_env: "ubuntu:GNOME",
      session_type: "wayland",
      has_xwayland: true,
      tray: { status: "available", detail: null },
      global_hotkeys: { status: "partial", detail: "Atalhos via XWayland" },
      auto_paste: { status: "partial", detail: "Requer portal RemoteDesktop" },
      overlay: { status: "partial", detail: null },
      active_app_detection: { status: "unavailable", detail: null },
      warnings: [],
      log_path: null,
    };

    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "get_platform_status") return waylandStatus;
      if (cmd === "get_linux_evdev_status") {
        return {
          enabled: false,
          active: false,
          readable_devices: 0,
          permission_denied: false,
          detail: null,
        };
      }
      if (cmd === "authorize_wayland_paste") {
        return {
          authorized: true,
          method: "xdg-desktop-portal",
          message: "Colagem automática autorizada no Wayland e salva para os próximos usos.",
        };
      }
      if (cmd === "get_config") {
        return {
          provider: "groq",
          openai_api_key: "",
          anthropic_api_key: "",
          openrouter_api_key: "",
          groq_api_key: "gsk_test",
          gemini_api_key: "",
          xai_api_key: "",
          llm_model: "llama-3.3-70b-versatile",
          visual_indicator: "both",
          overlay_position: "top",
          overlay_style: { scale: 1, opacity: 1, accent_color: "#f97316" },
          hotkey: "F9",
          hands_free_hotkey: "",
          repaste_hotkey: "",
          transcription_provider: "local",
          transcription_language: "pt",
          whisper_model: "parakeet_v3",
          microphone: "default",
          adapt_prompt_to_active_app: true,
          sound_feedback: true,
          skip_llm_formatting: false,
          start_minimized: false,
          mute_audio_while_recording: false,
          linux_evdev_enabled: false,
          onboarding_completed: true,
        };
      }
      return null;
    });

    const updaterStub = {
      status: "idle",
      currentVersion: "1.4.3",
      newVersion: null,
      notes: null,
      progress: 0,
      error: null,
      check: vi.fn(),
      install: vi.fn(),
      dismiss: vi.fn(),
    } as unknown as Parameters<typeof Settings>[0]["updater"];

    render(<Settings onBack={() => {}} updater={updaterStub} initialTab="hotkeys" />);

    expect(
      await screen.findByText("Integração Avançada Linux (Wayland / GNOME)")
    ).toBeInTheDocument();
    expect(screen.getByText(/whisper_app --toggle-record/)).toBeInTheDocument();

    const authBtn = screen.getByRole("button", {
      name: "Autorizar colagem automática (RemoteDesktop)",
    });
    fireEvent.click(authBtn);

    expect(
      await screen.findByText(
        "Colagem automática autorizada no Wayland e salva para os próximos usos."
      )
    ).toBeInTheDocument();

    const evdevCheckbox = screen.getByRole("checkbox", {
      name: /Modo avançado Linux \(evdev\)/i,
    });
    expect(evdevCheckbox).not.toBeChecked();
  });
});
