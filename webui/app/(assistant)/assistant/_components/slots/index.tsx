import { isProjectThread, type Session } from "@/lib/assistant";
import { approvals } from "./Approvals";
import { attachments } from "./Attachments";
import { capabilities } from "./Capabilities";
import { chatSettings } from "./ChatSettings";
import { contact } from "./Contact";
import { defense } from "./Defense";
import { devices } from "./Devices";
import { learningControl } from "./LearningControl";
import { live } from "./Live";
import { memoryProfile } from "./MemoryProfile";
import { notices } from "./Notices";
import { personaEditor } from "./PersonaEditor";
import { policy } from "./Policy";
import { projects } from "./Projects";
import { proposals } from "./Proposals";
import { provisioning } from "./Provisioning";
import { remember } from "./Remember";
import { resultDecision } from "./ResultDecision";
import { sessions } from "./Sessions";
import { teams } from "./Teams";
import { threads } from "./Threads";
import { topics } from "./Topics";
import { transcript } from "./Transcript";
import { watches } from "./Watches";
import { workControl } from "./WorkControl";
import { workList } from "./WorkList";
import type { MessageProps, Slot, SlotProps } from "./slot";

// The keys equal the domain names of the bridge.
const slots = {
  live,
  notices,
  approvals,
  work_list: workList,
  work_control: workControl,
  sessions,
  policy,
  chat_settings: chatSettings,
  persona_editor: personaEditor,
  learning_control: learningControl,
  proposals,
  threads,
  transcript,
  attachments,
  topics,
  watches,
  contact,
  devices,
  memory_profile: memoryProfile,
  remember,
  result_decision: resultDecision,
  provisioning,
  teams,
  defense,
  projects,
  capabilities,
} satisfies Record<string, Slot>;

export type Domain = keyof typeof slots;

export function isDomain(value: string): value is Domain {
  return Object.hasOwn(slots, value);
}

// Older hosts report no functions. Unknown names are ignored.
function offered(session: Session): { domain: Domain; slot: Slot }[] {
  const { domains } = session as Session & { domains?: unknown };
  if (!session.permissions_supported || !Array.isArray(domains)) return [];
  return Object.keys(slots).filter(isDomain)
    .filter(domain => domains.includes(domain))
    .map(domain => ({ domain, slot: slots[domain] }));
}

// The thread bar does not know the projects, and no copy of them is kept.
function fits(domain: Domain, state: SlotProps["state"]) {
  return !isProjectThread(state.threads?.current) || (domain !== "threads" && domain !== "transcript");
}

export function isOffered(session: Session, domain: Domain) {
  return offered(session).some(slot => slot.domain === domain);
}

export function slotTabs(session: Session, state: SlotProps["state"]) {
  return offered(session).flatMap(({ domain, slot }) => slot.tab && fits(domain, state) && (slot.shown?.(state) ?? true) ? [{ domain, ...slot.tab }] : []);
}

export function SlotHeaders(props: SlotProps) {
  return <>{offered(props.session).map(({ domain, slot: { header: Header } }) =>
    Header && fits(domain, props.state) && <Header key={domain} {...props} />)}</>;
}

// A named conversation gets only the functions that work there. A project keeps its own memory.
export function SlotMessages(props: MessageProps) {
  const conversation = props.state.threads?.current ?? props.state.history?.thread ?? null;
  return <>{offered(props.session).map(({ domain, slot: { message: Decorator, named } }) =>
    Decorator && (conversation === null || (named && !isProjectThread(conversation)))
      && <Decorator key={domain} {...props} />)}</>;
}

export function SlotSections(props: SlotProps) {
  return <>{offered(props.session).map(({ domain, slot: { section } }) => section && <section key={domain}>
    <h3>{section.label}</h3>
    <section.View {...props} />
  </section>)}</>;
}
