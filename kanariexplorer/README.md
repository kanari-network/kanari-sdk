This is a [Next.js](https://nextjs.org) project bootstrapped with [`create-next-app`](https://nextjs.org/docs/app/api-reference/cli/create-next-app).

## Getting Started

First, run the development server:

```bash
npm run dev
# or
yarn dev
# or
pnpm dev
# or
bun dev
```

Open [http://localhost:3000](http://localhost:3000) with your browser to see the result.

You can start editing the page by modifying `app/page.tsx`. The page auto-updates as you edit the file.

This project uses [`next/font`](https://nextjs.org/docs/app/building-your-application/optimizing/fonts) to automatically optimize and load [Geist](https://vercel.com/font), a new font family for Vercel.

## RPC endpoint configuration

The Explorer normally derives each authority's RPC URL by incrementing the selected endpoint's port by 10. For deployments where each node has a separate hostname (for example, behind Cloudflare Tunnel), configure `NEXT_PUBLIC_RPC_ENDPOINTS` as comma-separated `authority_id=url` entries:

```env
NEXT_PUBLIC_RPC_URL=https://rpc-devnet.example.com
NEXT_PUBLIC_RPC_ENDPOINTS=0x1=https://node1.example.com,0x2=https://node2.example.com,0x3=https://node3.example.com,0x4=https://node4.example.com
```

Each name must match an `authority_id` returned by `kanari_getNetworkStatus`. Mapped URLs are used for that authority; unmapped authorities retain the existing port-increment behavior. These URLs are public configuration, not a place for authentication tokens or other secrets. Set them in the deployment environment and rebuild/redeploy the Explorer.

## Learn More

To learn more about Next.js, take a look at the following resources:

- [Next.js Documentation](https://nextjs.org/docs) - learn about Next.js features and API.
- [Learn Next.js](https://nextjs.org/learn) - an interactive Next.js tutorial.

You can check out [the Next.js GitHub repository](https://github.com/vercel/next.js) - your feedback and contributions are welcome!

## Deploy on Vercel

The easiest way to deploy your Next.js app is to use the [Vercel Platform](https://vercel.com/new?utm_medium=default-template&filter=next.js&utm_source=create-next-app&utm_campaign=create-next-app-readme) from the creators of Next.js.

Check out our [Next.js deployment documentation](https://nextjs.org/docs/app/building-your-application/deploying) for more details.
