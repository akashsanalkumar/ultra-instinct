// Friendly aliases over the generated bindings.
import type {
  AdapterView_Serialize,
  AppSettings,
  CategoryInfo_Serialize,
  DownloadView_Serialize,
  ExtraSettings_Serialize,
  IncomingOffer,
  FormatOption_Serialize,
  GrabOptions,
  GrabProject_Serialize,
  GrabResult,
  GrabbedFile,
  IntegrationStatus_Serialize,
  LaneView_Serialize,
  QueueInfo,
  Schedule,
  SendDevice,
  SendEvent_Serialize,
  SendStatus,
  SendTransfer_Serialize,
  SoundSettings_Serialize,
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
export type ExtraSettings = ExtraSettings_Serialize;
export type SoundSettings = SoundSettings_Serialize;
export type SendTransfer = SendTransfer_Serialize;
export type SendEvent = SendEvent_Serialize;
export type { AppSettings, GrabOptions, GrabResult, GrabbedFile, IncomingOffer, QueueInfo, Schedule, SendDevice, SendStatus };

export function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return JSON.stringify(e);
}
