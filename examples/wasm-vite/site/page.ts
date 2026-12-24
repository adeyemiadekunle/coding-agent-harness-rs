// Adds a copy button to each block of code.
for (const block of document.querySelectorAll("article pre")) {
  const frame = document.createElement("div");
  frame.className = "code";
  const button = document.createElement("button");
  button.type = "button";
  button.textContent = "copy";
  button.onclick = async () => {
    try {
      await navigator.clipboard.writeText(block.textContent?.trimEnd() ?? "");
      button.textContent = "copied";
    } catch {
      button.textContent = "failed";
    }
    setTimeout(() => (button.textContent = "copy"), 1500);
  };
  block.replaceWith(frame);
  frame.append(block, button);
}
