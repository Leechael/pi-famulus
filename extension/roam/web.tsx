import { defineFacet, Translations } from "@earendil-works/pi-roam/v1";
import { rankLabel } from "@earendil-works/pi-roam/v1/mentions";
import { ForumIcon, useHost } from "@earendil-works/pi-roam/v1/web";
import {
  mentionType,
  type SourceItem,
  type SourceProps,
  useMentionSearch,
} from "@earendil-works/pi-roam/v1/web/mentions";
import { useCallback } from "react";
import { FamulusPeerMention, type FamulusPeerSubject } from "./contract.ts";
import { messages } from "./messages.ts";
import { FamulusPeers } from "./own.ts";

const ITEMS_MAX = 20;

function PeerSource(props: SourceProps<FamulusPeerSubject>) {
  const host = useHost();
  const { base, purpose, scope, where } = props;

  const search = useCallback(
    async (query: string, ctx: Parameters<typeof host.get>[2]): Promise<readonly SourceItem<FamulusPeerSubject>[]> => {
      if (!base || purpose !== "insert") return [];
      const peersRemote = await host.get(FamulusPeers, { workspace: scope.workspace }, ctx);
      const { peers, truncated } = await peersRemote.list(
        {
          ...(query.trim() ? { query } : {}),
          ...(where.session ? { excludeSession: where.session } : {}),
        },
        ctx,
      );
      const trimmed = query.trim();
      const items: SourceItem<FamulusPeerSubject>[] = [];
      for (const peer of peers) {
        const label = truncated ? peer.id : peer.address;
        const score = trimmed
          ? Math.max(
              rankLabel(trimmed, peer.address),
              rankLabel(trimmed, peer.name),
              rankLabel(trimmed, peer.id),
              peer.host ? rankLabel(trimmed, peer.host) : 0,
              peer.cwd ? rankLabel(trimmed, peer.cwd) : 0,
            )
          : 50;
        if (trimmed && score <= 0) continue;
        const hintParts = [peer.harness, peer.status, peer.host, peer.cwd].filter(Boolean);
        items.push({
          key: peer.id,
          subject: {
            id: peer.id,
            ...(peer.name ? { name: peer.name } : {}),
            ...(peer.host ? { host: peer.host } : {}),
            ...(peer.harness ? { harness: peer.harness } : {}),
          },
          label,
          ...(hintParts.length > 0 ? { hint: hintParts.join(" · ") } : {}),
          score,
        });
        if (items.length >= ITEMS_MAX) break;
      }
      return items;
    },
    [host, base, purpose, scope.workspace, where.session],
  );

  useMentionSearch(props, search);
  return null;
}

export default defineFacet((_host, self) => {
  mentionType(self, FamulusPeerMention, {
    title: messages.message("peersTitle"),
    icon: ForumIcon,
    source: PeerSource,
    describe: () => messages.message("peerMention"),
  });
  self.contribute(Translations, messages.translations);
});
