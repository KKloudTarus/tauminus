// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { PhoneTab } from "@/app/PhoneFrame.tsx";

export type MainScreen = PhoneTab;

/** Screens accepted by the phone workspace, including destinations opened from a tab. */
export type PhoneRoute =
  | MainScreen
  | "New tab"
  | "Tabs"
  | "Compose"
  | "Needs input"
  | "Host settings"
  | "Files"
  | "Changes"
  | "Ports"
  | "Transfers"
  | "Preview"
  | "Host tools"
  | "Settings"
  | "Session sharing"
  | "Start";

export type SubScreen = Exclude<PhoneRoute, MainScreen>;
