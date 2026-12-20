// Class merging that knows the Skyline theme. The stock `cn` treats any
// `text-<name>` it does not know as a colour, so `cn("text-ui", "text-muted")`
// would drop the size; it also does not know the named durations, easings
// and shadows. Registered here once, next to the theme in index.css.

import { createCn } from "cn/config";

export const cn = createCn({
  extend: {
    theme: {
      text: ["2xs", "kbd", "pip", "tag", "ui", "title", "lead", "heading", "page", "display"],
      leading: ["title", "subhead"],
      shadow: ["sheet", "raised", "overlay", "thumb"],
      ease: ["enter", "exit", "settle"],
      tracking: ["sheet", "title", "wordmark", "figure"],
      "inset-shadow": ["rule", "cursor", "changed", "hairline"],
      "font-weight": ["book"],
      spacing: ["header", "sider", "sider-compact"],
    },
    classGroups: {
      duration: [{ duration: ["press", "fast", "base", "slow", "exit"] }],
    },
  },
});
