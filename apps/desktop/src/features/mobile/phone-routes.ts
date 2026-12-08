// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

export type MainScreen = "Terminal" | "Agents" | "Hosts" | "More";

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
