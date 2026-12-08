#!/usr/bin/env bash
# Print the Homebrew formula for a podlight release.
#
#   packaging/homebrew/formula.sh VERSION DIR > podlight.rb
#
# VERSION is the release version without the leading v (0.1.0). DIR holds the
# release archives' checksum files, podlight-vVERSION-TARGET.tar.gz.sha256, as
# the release workflow uploads them.
set -euo pipefail

version=${1:?usage: formula.sh VERSION DIR}
dir=${2:?usage: formula.sh VERSION DIR}
repo=${PODLIGHT_REPO:-wutiphong/podlight}
# Where the archives are; the release workflow points this at a local folder
# (file://...) to install the formula before anything is published.
base=${PODLIGHT_BASE_URL:-https://github.com/$repo/releases/download/v$version}

targets=(aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu)

# Check every checksum first: an exit inside $(...) below would only leave
# the subshell, and the formula would be printed with an empty sha256.
missing=0
for t in "${targets[@]}"; do
  f="$dir/podlight-v$version-$t.tar.gz.sha256"
  [[ -s $f ]] || { echo "missing $f" >&2; missing=1; }
done
((missing == 0)) || exit 1

sha() {
  cut -d' ' -f1 "$dir/podlight-v$version-$1.tar.gz.sha256"
}

url() {
  echo "$base/podlight-v$version-$1.tar.gz"
}

cat <<EOF
class Podlight < Formula
  desc "Terminal UI for Kubernetes"
  homepage "https://github.com/$repo"
  license "MIT"

  on_macos do
    on_arm do
      url "$(url aarch64-apple-darwin)"
      sha256 "$(sha aarch64-apple-darwin)"
    end
    on_intel do
      url "$(url x86_64-apple-darwin)"
      sha256 "$(sha x86_64-apple-darwin)"
    end
  end

  on_linux do
    on_arm do
      url "$(url aarch64-unknown-linux-gnu)"
      sha256 "$(sha aarch64-unknown-linux-gnu)"
    end
    on_intel do
      url "$(url x86_64-unknown-linux-gnu)"
      sha256 "$(sha x86_64-unknown-linux-gnu)"
    end
  end

  def install
    bin.install "podlight"
    prefix.install "THIRD_PARTY_THEMES.md"
  end

  test do
    assert_match "podlight #{version}", shell_output("#{bin}/podlight --version")
  end
end
EOF
