import { invoke } from "@tauri-apps/api/core";
import { wrapCmdError } from "../types/ssh";

export type X11Mode = "managed_vcxsrv" | "external" | "disabled" | "unavailable";

export interface X11StatusDto {
  enabled: boolean;
  running: boolean;
  mode: X11Mode;
  resolvedDisplay: string | null;
  message: string;
}

export const x11Api = {
  async setConfig(enabled: boolean, displayAddress: string): Promise<void> {
    try {
      await invoke("x11_set_config", { enabled, displayAddress });
    } catch (err) {
      throw wrapCmdError(err);
    }
  },

  async getStatus(): Promise<X11StatusDto> {
    try {
      return await invoke<X11StatusDto>("x11_get_status");
    } catch (err) {
      throw wrapCmdError(err);
    }
  },
};
