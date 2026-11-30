// Reconstruct the published lock layout from Homebridge's persisted AIDs/IIDs.
const { readFileSync, writeFileSync, renameSync } = require('node:fs');
const { join } = require('node:path');
const { randomUUID } = require('node:crypto');

async function buildLayout(hap, config, cache, identifiers, firmware) {
  const { Accessory, Bridge, Characteristic: C, Service: S, uuid } = hap;
  const platforms = config.platforms.filter(x => x.platform === 'UfanetAccess');
  if (platforms.length !== 1) throw new Error('Expected one Ufanet lock platform');
  const { refs, _bridge: child, ring } = platforms[0];
  if (!/^06(?::[0-9A-F]{2}){5}$/.test(child?.username) || child.port !== 51869 ||
      ring || refs.length !== 2 || new Set(refs).size !== 2 || cache.length !== refs.length) {
    throw new Error('Unexpected production child bridge');
  }
  const bridge = new Bridge(child.name, uuid.generate('HomeBridge'));
  const info = bridge.getService(S.AccessoryInformation);
  const original = config.bridge;
  info.setCharacteristic(C.Manufacturer, child.manufacturer || original.manufacturer || 'homebridge.io');
  info.setCharacteristic(C.Model, child.model || original.model || 'homebridge');
  info.setCharacteristic(C.SerialNumber, child.serialNumber || child.username);
  info.setCharacteristic(C.FirmwareRevision, child.firmwareRevision || original.firmwareRevision || firmware);
  bridge.addService(S.ProtocolInformation).setCharacteristic(C.Version, '1.1.0');

  const refByUUID = new Map();
  for (const ref of refs) {
    if (!/^[0-9a-f]{12}$/.test(ref)) throw new Error('Invalid configured lock reference');
    const UUID = uuid.generate('homebridge-ufanet-access:' + ref);
    refByUUID.set(UUID.toLowerCase(), ref);
  }
  for (const row of cache) {
    if (row.plugin !== 'homebridge-ufanet-access' || row.platform !== 'UfanetAccess' ||
        !refByUUID.has(row.UUID.toLowerCase()) || row.services.length !== 2) {
      throw new Error('Unexpected cached lock');
    }
    const lock = Accessory.deserialize(row);
    if (!lock.getService(S.LockMechanism) || !lock.getService(S.AccessoryInformation)) {
      throw new Error('Expected one lock service');
    }
    bridge.addBridgedAccessory(lock);
  }
  function requireID(key) {
    const id = identifiers[key];
    if (!Number.isSafeInteger(id) || id <= 0) throw new Error('Missing published HAP identifier');
    return id;
  }
  bridge._assignIDs({
    getAID: requireID,
    getIID: (aid, sid, subtype, cid) => requireID([aid, sid, subtype, cid].filter(Boolean).join('|')),
  });
  const accessoryRefs = Object.fromEntries(
    bridge.bridgedAccessories.map(a => [a.aid, refByUUID.get(a.UUID.toLowerCase())])
  );
  const accessories = await bridge.toHAP(undefined, false);
  return { username: child.username, refs: accessoryRefs, accessories };
}

async function main() {
  const [moduleRoot, state, output] = process.argv.slice(2);
  if (!moduleRoot || !state || !output) throw new Error('Pass Homebridge package, state and destination paths');
  const hap = require(join(moduleRoot, 'node_modules/@homebridge/hap-nodejs'));
  const json = path => JSON.parse(readFileSync(path, 'utf8'));
  const config = json(join(state, 'config.json'));
  const child = config.platforms.find(x => x.platform === 'UfanetAccess')?._bridge;
  if (!/^06(?::[0-9A-F]{2}){5}$/.test(child?.username)) throw new Error('Invalid child identity');
  const fileId = child.username.replace(/:/g, '');
  const persist = join(state, 'persist');
  const cache = json(join(state, 'accessories', 'cachedAccessories.' + fileId));
  const identifiers = json(join(persist, 'IdentifierCache.' + fileId + '.json')).cache;
  const profile = await buildLayout(hap, config, cache, identifiers, json(join(moduleRoot, 'package.json')).version);
  const pending = output + '.' + randomUUID();
  writeFileSync(pending, JSON.stringify(profile), { mode: 0o600, flag: 'wx' });
  renameSync(pending, output);
}

if (require.main === module) {
  main().catch(error => {
    console.error('Lock migration: ' + error.message);
    process.exitCode = 1;
  });
}
module.exports = { buildLayout };
