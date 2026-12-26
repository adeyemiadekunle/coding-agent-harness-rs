// Adds a copy button to each block of code.
for (const block of document.querySelectorAll("article pre")) {
  const frame = document.createElement("div");
  frame.className = "code";
  const button = document.createElement("button");
  button.type = "button";
  button.textContent = "Copy";
  button.onclick = async () => {
    try {
      await navigator.clipboard.writeText(block.textContent?.trimEnd() ?? "");
      button.textContent = "Copied";
    } catch {
      button.textContent = "Failed";
    }
    setTimeout(() => (button.textContent = "Copy"), 1500);
  };
  block.replaceWith(frame);
  frame.append(block, button);
}
