// STRATUM_DASHBOARD_TARGET picks the build:
//   standalone (default) - Node server with the /api proxy route (Full)
//   static               - plain files in out/, served by the stratum binary (Lite)
const isStatic = process.env.STRATUM_DASHBOARD_TARGET === "static"

/** @type {import('next').NextConfig} */
const nextConfig = {
  // See https://lucide.dev/guide/packages/lucide-react#nextjs-example
  transpilePackages: ["lucide-react"],

  ...(isStatic
    ? {
        output: "export",
        // /logs becomes logs/index.html, so every route is a real file.
        trailingSlash: true,
        // There is no Next.js server to resize images in the static build.
        images: { unoptimized: true },
        // Only .tsx/.jsx files are routes here, so the proxy at
        // app/api/[...path]/route.ts is left out of the static build.
        // A one-item array breaks Next 15.2.8 ("pageExtensions.map is not a function").
        pageExtensions: ["tsx", "jsx"],
      }
    : {
        // Standalone output for the Full Docker image.
        output: "standalone",
      }),
}

export default nextConfig
