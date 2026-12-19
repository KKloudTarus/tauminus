// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The one module that imports the icon package. Everything else imports an
// icon from here, so swapping the package or its weight touches this file
// only. oxlint (no-restricted-imports) and primitives-rules.test.ts both
// enforce it. Icons are decorative: the control that holds one carries the
// accessible name.

import { createElement, type SVGProps } from "react";
import {
  Add01Icon,
  AddSquareIcon,
  Alert02Icon,
  AlertCircleIcon,
  AppWindowIcon,
  ArrowDown01Icon,
  ArrowDown02Icon,
  ArrowExpandIcon,
  ArrowLeft02Icon,
  ArrowLeftToLineIcon,
  ArrowRight01Icon,
  ArrowRight02Icon,
  ArrowRightToLineIcon,
  ArrowShrinkIcon,
  ArrowUp02Icon,
  ArrowUpRight01Icon,
  BubbleChatIcon,
  Cancel01Icon,
  CancelCircleIcon,
  CancelSquareIcon,
  CheckmarkCircle02Icon,
  CircleIcon,
  CircleDashedIcon,
  CircleMinusIcon,
  CircleSlashIcon,
  CloudUploadIcon,
  CodeIcon,
  CommandIcon,
  Copy01Icon,
  CubeIcon,
  Delete02Icon,
  DiffIcon,
  Download01Icon,
  EqualSignIcon,
  File01Icon,
  File02Icon,
  FileCodeIcon,
  FileLockIcon,
  FileZipIcon,
  FilterIcon,
  Folder01Icon,
  FolderAddIcon,
  FolderOpenIcon,
  GitBranchIcon,
  GitPullRequestIcon,
  GlobeIcon,
  HelpCircleIcon,
  HierarchyIcon,
  HistoryIcon,
  InformationCircleIcon,
  Key01Icon,
  Layers01Icon,
  Layout01Icon,
  LayoutLeftIcon,
  Layout2ColumnIcon,
  Layout2RowIcon,
  Link01Icon,
  ListTreeIcon,
  ListViewIcon,
  Loading03Icon,
  LockKeyIcon,
  MinusSignIcon,
  MinusSignSquareIcon,
  MoreHorizontalIcon,
  MoreVerticalIcon,
  PauseIcon,
  PencilIcon,
  PlayIcon,
  PlugIcon,
  PowerIcon,
  RadioTowerIcon,
  RecordIcon,
  RefreshIcon,
  Robot01Icon,
  RotateCcwIcon,
  RotateCwIcon,
  ScrollIcon,
  Search01Icon,
  SentIcon,
  ServerStack01Icon,
  Settings01Icon,
  Share08Icon,
  SlidersHorizontalIcon,
  SquareIcon,
  SquareSlashIcon,
  SquareTerminalIcon,
  StarIcon,
  StopIcon,
  Target01Icon,
  TerminalIcon,
  TextWrapIcon,
  Tick02Icon,
  Upload01Icon,
  UserIcon,
  UserQuestion01Icon,
  ViewIcon,
  ViewOffIcon,
  WifiOff01Icon,
  Wrench01Icon,
} from "@hugeicons/core-free-icons";

export interface IconProps extends SVGProps<SVGSVGElement> {
  size?: number | string;
  weight?: "regular" | "bold" | "fill";
  mirrored?: boolean;
}

function adapt(glyph: typeof Add01Icon) {
  const regular = glyph.map(([tag, attrs]) => createElement(tag, attrs));
  return function Adapted({ size = 16, weight = "regular", mirrored, ...props }: IconProps) {
    const filled = weight === "fill";
    // Filled tab activity marks retain the inner dots or exclamation on their own surface.
    const children =
      weight === "regular"
        ? regular
        : glyph.map(([tag, attrs], index) =>
            createElement(tag, {
              ...attrs,
              strokeWidth: weight === "bold" ? 2.5 : attrs["strokeWidth"],
              stroke: filled && index > 0 ? "var(--tm-bg)" : attrs["stroke"],
            }),
          );
    return (
      <svg
        width={size}
        height={size}
        viewBox="0 0 24 24"
        fill={filled ? "currentColor" : "none"}
        aria-hidden
        {...props}
      >
        {mirrored ? <g transform="translate(24 0) scale(-1 1)">{children}</g> : children}
      </svg>
    );
  };
}

export const ArrowLeft = adapt(ArrowLeft02Icon);
export const ArrowRight = adapt(ArrowRight02Icon);
export const ArrowDown = adapt(ArrowDown02Icon);
export const Refresh = adapt(RefreshIcon);
export const Undo = adapt(RotateCcwIcon);
export const AppMark = adapt(AppWindowIcon);
export const Funnel = adapt(FilterIcon);
export const Star = adapt(StarIcon);
export const Equalize = adapt(EqualSignIcon);
/** The pane layout button: a window with its panes. */
export const PaneLayout = adapt(Layout01Icon);
export const ChevronDown = adapt(ArrowDown01Icon);
export const ChevronRight = adapt(ArrowRight01Icon);
export const Check = adapt(Tick02Icon);
export const CheckCircle = adapt(CheckmarkCircle02Icon);
/** A dependency that is not installed, or not known yet. */
export const NotInstalled = adapt(CircleDashedIcon);
/** A newer version is available. */
export const UpdateAvailable = adapt(ArrowUpRight01Icon);
export const CommandKey = adapt(CommandIcon);
export const Copy = adapt(Copy01Icon);
export const Play = adapt(PlayIcon);
export const Stop = adapt(StopIcon);
export const Download = adapt(Download01Icon);
export const More = adapt(MoreHorizontalIcon);
export const MoreVertical = adapt(MoreVerticalIcon);
export const Info = adapt(InformationCircleIcon);
export const Minus = adapt(MinusSignIcon);
export const Pencil = adapt(PencilIcon);
export const Plus = adapt(Add01Icon);
export const Trash = adapt(Delete02Icon);
export const Warning = adapt(Alert02Icon);
export const WarningCircle = adapt(AlertCircleIcon);
export const Close = adapt(Cancel01Icon);
export const BroadcastIcon = adapt(RadioTowerIcon);
export const Maximize = adapt(ArrowExpandIcon);
export const Restore = adapt(ArrowShrinkIcon);
export const Share = adapt(Share08Icon);
export const SplitPane = adapt(Layout2ColumnIcon);
/** The editor's source view, its soft wrap, and sending a path to an agent. */
export const SourceView = adapt(CodeIcon);
export const WrapLines = adapt(TextWrapIcon);
export const SendTo = adapt(SentIcon);
/** Activity marks: each has its own shape, so none is told apart by color alone. */
export const Dot = adapt(CircleIcon);
export const AsksInput = adapt(BubbleChatIcon);
/** Agent status marks: one distinct shape per status word (9.2-R5). */
export const Failed = adapt(CancelCircleIcon);
export const Interrupted = adapt(PauseIcon);
export const Starting = adapt(RotateCwIcon);
export const Working = adapt(Loading03Icon);
export const Cancelled = adapt(CircleSlashIcon);
export const NoResult = adapt(CircleMinusIcon);
export const Unconfirmed = adapt(HelpCircleIcon);
export const Unknown = adapt(UserQuestion01Icon);
/** A person: the account a host signs in as. */
export const UserMark = adapt(UserIcon);
export const Search = adapt(Search01Icon);
export const Settings = adapt(Settings01Icon);
/** The app's own Settings in the sidebar and rail, as the reference draws it. */
export const Preferences = adapt(SlidersHorizontalIcon);
export const Power = adapt(PowerIcon);
export const StartScreen = adapt(Layout01Icon);
export const TerminalMark = adapt(TerminalIcon);
/** A terminal tab: the window outline, as tabs and tree rows show it. */
export const TerminalTab = adapt(SquareTerminalIcon);
/** A coding agent, as the launcher lists one. */
export const AgentMark = adapt(Robot01Icon);
/** A web page, as the launcher's Web preview. */
export const WebPage = adapt(GlobeIcon);
/** Hidden files shown, and hidden, as the Files tab's toggle. */
export const Eye = adapt(ViewIcon);
export const EyeOff = adapt(ViewOffIcon);
/** The Git branch a project folder is on. */
export const GitBranch = adapt(GitBranchIcon);
/** A project's Git changes, as the reference marks them. */
export const GitChanges = adapt(GitPullRequestIcon);
/** Tab menu marks, so every item of the reference's tab menu has one. */
export const CloseAll = adapt(CancelSquareIcon);
export const CloseOthers = adapt(SquareSlashIcon);
export const CloseLeft = adapt(ArrowLeftToLineIcon);
export const CloseRight = adapt(ArrowRightToLineIcon);
export const SplitDown = adapt(Layout2RowIcon);
export const RecordMark = adapt(RecordIcon);
export const CapturesMark = adapt(ListViewIcon);
export const Upload = adapt(Upload01Icon);
export const SyncMark = adapt(CloudUploadIcon);
/** A live connection, as the status bar marks the focused pane's host. */
export const Connected = adapt(Link01Icon);
export const CollapseAll = adapt(MinusSignSquareIcon);
export const ExpandAll = adapt(AddSquareIcon);
export const Reveal = adapt(Target01Icon);
export const File = adapt(File01Icon);
export const FileCode = adapt(FileCodeIcon);
export const FileLock = adapt(FileLockIcon);
export const FileText = adapt(File02Icon);
export const FileZip = adapt(FileZipIcon);
export const Folder = adapt(Folder01Icon);
export const FolderPlus = adapt(FolderAddIcon);
export const FolderOpen = adapt(FolderOpenIcon);
/** A workspace saved earlier, as Restore session. */
export const History = adapt(HistoryIcon);
/** Up one folder, in the folder browser. */
export const ArrowUp = adapt(ArrowUp02Icon);
/** A folder that cannot be opened. */
export const Locked = adapt(LockKeyIcon);
/** A host that could not be reached. */
export const Offline = adapt(WifiOff01Icon);
/** A saved host whose system is not known yet. */
export const Server = adapt(ServerStack01Icon);
/** Tabs that hold tmux panes. */
export const Layers = adapt(Layers01Icon);
export const Wrench = adapt(Wrench01Icon);
/** Host tools sections: Keys & vaults, Tunnels and Terminal tools. */
/** The window's Maximize, a square as on Windows; Restore down draws two (`Copy`, mirrored). */
export const WindowMaximize = adapt(SquareIcon);
export const KeyMark = adapt(Key01Icon);
export const TunnelMark = adapt(HierarchyIcon);
export const ScrollMark = adapt(ScrollIcon);
/** A serial port, as a tab's origin. */
export const SerialMark = adapt(PlugIcon);
/** A connection to another machine, as a tab's origin. */
export const RemoteMark = adapt(GlobeIcon);
/** A project that came from Herdr. */
export const HerdrMark = adapt(CubeIcon);
/** A panel on the left edge; mirrored for the Inspector on the right. */
export const PanelLeftClosed = adapt(LayoutLeftIcon);
export function PanelRightClosed(props: IconProps) {
  return <PanelLeftClosed mirrored {...props} />;
}
// Fill the sidebar inside the glyph while leaving the button background neutral.
export const PanelLeft = adapt([
  ...LayoutLeftIcon,
  [
    "path",
    { key: "panel", fill: "currentColor", d: "M9 2.5V21.5Q2.5 21.5 2.5 15V9Q2.5 2.5 9 2.5Z" },
  ],
]);
export function PanelRight(props: IconProps) {
  return <PanelLeft mirrored {...props} />;
}
/** Show diff, in the Changes toolbar. */
export const ShowDiff = adapt(DiffIcon);
/** Group by directory, in the Changes toolbar. */
export const GroupByFolder = adapt(ListTreeIcon);
