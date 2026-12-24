/** The project that the agent starts with. The test fails until someone fixes the bug. */
export const PROJECT: Record<string, string> = {
  "README.md": `# slug

Turns titles into names for web addresses.

    ./slug.sh "Hello, World"   # hello-world

Run the tests with ./test.sh
`,
  "slug.sh": `#!/bin/bash
# Usage: ./slug.sh "Some Title"

title="$1"

# TODO: keep letters with accents, such as é
echo "$title" | tr 'A-Z' 'a-z' | sed -e 's/[^a-z0-9]/-/g'
`,
  "test.sh": `#!/bin/bash
# TODO: also test titles with numbers

failed=0
check() {
  got=$(./slug.sh "$1")
  if [ "$got" = "$2" ]; then
    echo "ok    $1"
  else
    echo "FAIL  $1: expected $2, got $got"
    failed=1
  fi
}

check "Hello World" "hello-world"
check "Hello, World!" "hello-world"
check "  Spaces around  " "spaces-around"

exit $failed
`,
  "docs/notes.md": `# Notes

- TODO: say which characters are allowed
`,
};
