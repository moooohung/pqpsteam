import { readFileSync, writeFileSync } from 'node:fs';

const config = JSON.parse(readFileSync('/opt/asf/config/ASF.json', 'utf8'));
for (const id of process.argv.slice(2)) {
	const response = await fetch(`http://127.0.0.1:1242/Api/FreePackages/main/GetProductInfo?packageIDs=${id}`, {
		headers: { Authentication: config.IPCPassword },
	});
	if (!response.ok) throw new Error(`ASF returned ${response.status} for package ${id}`);
	const envelope = await response.json();
	const data = envelope.Result[0];
	if (process.env.PICS_OUTPUT) writeFileSync(process.env.PICS_OUTPUT, JSON.stringify(data));
	const packages = data.Packages ?? {};
	const values = Object.entries(packages).map(([packageId, info]) => {
		const children = info.KeyValues?.Children ?? [];
		const extended = children.find((child) => child.Name === 'extended');
		const fields = (extended?.Children ?? [])
			.filter((child) => /countr|restrict|allow|gift|trade/i.test(child.Name))
			.map((child) => `${child.Name}=${child.Value}`)
			.sort();
		return { packageId, fields };
	});
	console.log(JSON.stringify(values));
}
