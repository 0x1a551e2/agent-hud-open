import { share } from "@agent-hud/ui/format";
import { useFormat, useT } from "@agent-hud/ui/format-context";
import type { SessionDetail, SessionTokens } from "@agent-hud/protocol";
import { presentKinds, type TokenKindName } from "../lib/sessions";
import {
  ColorKey,
  compact,
  integer,
  kindColor,
  kindLabel,
  numeric,
  row,
  type Theme,
} from "./SessionTheme";

const displayOrder: readonly TokenKindName[] = [
  "input",
  "reasoning",
  "output",
  "cacheRead",
  "cacheWrite",
];

/** Expandable token breakdown under the session figures strip: a proportional
 * bar, all five token kinds, and own vs sub-agent totals when present. */
export function TokenBreakdownDrawer({
  totals,
  own,
  subagents,
  reviews,
  theme,
}: {
  totals: SessionTokens;
  own: SessionTokens | null;
  subagents: SessionTokens | null;
  reviews: SessionDetail["reviews"] | null;
  theme: Theme;
}) {
  const t = useT();
  const { language } = useFormat();
  const total = totals.total;
  const barKinds = presentKinds(totals);
  const exclCache = Math.max(0, total - totals.cacheRead);
  return (
    <div
      style={{
        borderTop: `1px solid ${theme.divider}`,
        marginTop: 8,
        padding: "10px 8px 2px",
        display: "grid",
        gap: 8,
      }}
    >
      {total > 0 && (
        <div
          aria-hidden="true"
          style={{
            display: "flex",
            gap: 1.5,
            height: 5,
            overflow: "hidden",
            borderRadius: 3,
          }}
        >
          {barKinds.map(({ kind, value }) => (
            <span
              key={kind}
              style={{
                flex: `${value / total} 1 0`,
                minWidth: 1,
                background: kindColor(theme, kind),
              }}
            />
          ))}
        </div>
      )}
      <div
        style={{
          display: "grid",
          gridTemplateColumns: "repeat(auto-fit, minmax(112px, 1fr))",
          gap: "6px 14px",
        }}
      >
        {displayOrder.map((kind) => {
          const value = totals[kind] ?? 0;
          return (
            <div
              key={kind}
              title={`${kindLabel(kind, language)} ${integer(value)}`}
              style={{ ...row, fontSize: 11, gap: 6 }}
            >
              <ColorKey color={kindColor(theme, kind)}>
                <span style={{ color: theme.secondary }}>
                  {kindLabel(kind, language)}
                </span>
              </ColorKey>
              <strong
                style={{ marginLeft: "auto", fontWeight: 600, ...numeric }}
              >
                {compact(value)}
              </strong>
              <span
                style={{
                  width: 30,
                  textAlign: "right",
                  color: theme.secondary,
                  ...numeric,
                }}
              >
                {total > 0 ? share(value, total) : "—"}
              </span>
            </div>
          );
        })}
      </div>
      <div
        style={{
          ...row,
          flexWrap: "wrap",
          gap: "4px 14px",
          fontSize: 11,
          color: theme.secondary,
        }}
      >
        <span>
          {t("Excl. cache reads {{tokens}}", { tokens: compact(exclCache) })}
        </span>
        {own && (
          <span style={numeric}>
            {t("Main session")} {compact(own.total)}
          </span>
        )}
        {subagents && (
          <span style={numeric}>
            {t("Sub-agents")} {compact(subagents.total)}
          </span>
        )}
        {reviews && (
          <span style={numeric}>
            {t("Auto-reviews ({{total}})", { total: reviews.count })}{" "}
            {compact(reviews.tokens.total)}
          </span>
        )}
      </div>
    </div>
  );
}
