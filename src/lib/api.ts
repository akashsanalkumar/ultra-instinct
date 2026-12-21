// Friendly aliases over the generated bindings.
import type {
  AdapterView_Serialize,
  AppSettings,
  CategoryInfo_Serialize,
  DownloadView_Serialize,
  FormatOption_Serialize,
  GrabOptions,
  GrabProject_Serialize,
  GrabResult,
  GrabbedFile,
  IntegrationStatus_Serialize,
  LaneView_Serialize,
  QueueInfo,
  Schedule,
  ToolsStatus_Serialize,
  TorrentPreview_Serialize,
  VideoProbe_Serialize,
  VideoRequest_Serialize,
} from "../bindings/commands";

export { commands, events } from "../bindings/commands";
export type Download = DownloadView_Serialize;
export type Lane = LaneView_Serialize;
export type Adapter = AdapterView_Serialize;
export type Category = CategoryInfo_Serialize;
export type Format = FormatOption_Serialize;
export type VideoProbe = VideoProbe_Serialize;
export type TorrentPreview = TorrentPreview_Serialize;
export type Tools = ToolsStatus_Serialize;
export type Integration = IntegrationStatus_Serialize;
export type VideoRequest = VideoRequest_Serialize;
export type GrabProject = GrabProject_Serialize;
export type { AppSettings, GrabOptions, GrabResult, GrabbedFile, QueueInfo, Schedule };

export function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return JSON.stringify(e);
}
