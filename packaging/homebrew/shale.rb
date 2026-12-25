cask "shale" do
  arch arm: "aarch64-apple-darwin", intel: "x86_64-apple-darwin"

  version "0.1.0"
  sha256 arm:   "REPLACE_WITH_AARCH64_APPLE_DARWIN_DMG_SHA256",
         intel: "REPLACE_WITH_X86_64_APPLE_DARWIN_DMG_SHA256"

  url "https://github.com/nkmohit/shale/releases/download/v#{version}/shale-#{version}-#{arch}.dmg"
  name "Shale"
  desc "GPU-native, local-first AI desktop client"
  homepage "https://github.com/nkmohit/shale"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on macos: ">= :big_sur"

  app "Shale.app"

  uninstall quit: "dev.shale.app"

  zap trash: [
    "~/Library/Application Support/shale",
    "~/Library/Application Support/dev.shale.app",
    "~/Library/Caches/dev.shale.app",
    "~/Library/Preferences/dev.shale.app.plist",
    "~/Library/Saved Application State/dev.shale.app.savedState",
  ]
end
