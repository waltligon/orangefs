cask "orangefs-client" do
  version "0.1.0"
  sha256 :no_check # replace with the sha256 of the released dmg

  url "https://github.com/omnibond/orangefs/releases/download/macos-client-#{version}/OrangeFS-Client-#{version}.dmg"
  name "OrangeFS Client"
  desc "Loopback NFSv3 client for OrangeFS (no kernel extension, no macFUSE)"
  homepage "https://github.com/omnibond/orangefs"

  depends_on macos: ">= :ventura"

  pkg "OrangeFS-Client-#{version}.pkg"

  uninstall pkgutil: "com.omnibond.orangefs-client",
            delete:  "/usr/local/orangefs"

  zap trash: [
    "~/Library/Application Support/OrangeFS",
    "~/Library/LaunchAgents/com.omnibond.orangefs-agent.plist",
    "~/Library/Logs/OrangeFS",
  ]
end
