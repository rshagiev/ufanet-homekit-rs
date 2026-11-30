// Generate a Homebridge-shaped layout and real, disposable HAP credentials.
const { generateKeyPairSync, randomUUID } = require('node:crypto');
const { readFileSync, writeFileSync, mkdirSync } = require('node:fs');
const { join, resolve } = require('node:path');

async function main() {
  const [hapModule, outputDirectory] = process.argv.slice(2);
  if (!hapModule || !outputDirectory) throw new Error('Pass HAP-NodeJS directory and a new output directory');
  const modulePath = resolve(hapModule);
  const { Accessory, Bridge, Categories, Characteristic, HAPStorage, Service, uuid } = require(modulePath);
  const { AccessoryInfo } = require(join(modulePath, 'dist/lib/model/AccessoryInfo.js'));
  const { IdentifierCache } = require(join(modulePath, 'dist/lib/model/IdentifierCache.js'));

  const output = resolve(outputDirectory);
  const persist = join(output, 'persist');
  mkdirSync(output, { mode: 0o700 });
  mkdirSync(persist, { mode: 0o700 });
  HAPStorage.setCustomStoragePath(persist);
  const accessoryId = '02:00:00:00:91:12';
  const bridge = new Bridge('Pilot Ufanet locks', uuid.generate('ufanet:pilot:bridge'));
  const cache = new IdentifierCache(accessoryId);
  for (const label of ['home', 'parents']) {
    const name = 'Pilot ' + label;
    const accessory = new Accessory(name, uuid.generate('ufanet:pilot:' + label));
    // Old caches can retain gaps from previously published objects.
    cache.getAID(uuid.generate('ufanet:pilot:removed:' + label));
    cache.getAID(accessory.UUID);
    cache.getIID(accessory.UUID, Service.Switch.UUID, 'removed');
    accessory.category = Categories.DOOR_LOCK;
    const lock = new Service.LockMechanism(name);
    lock.setCharacteristic(Characteristic.LockCurrentState, Characteristic.LockCurrentState.SECURED);
    lock.setCharacteristic(Characteristic.LockTargetState, Characteristic.LockTargetState.SECURED);
    accessory.addService(lock);
    bridge.addBridgedAccessory(accessory);
  }
  bridge._assignIDs(cache);
  const accessories = await bridge.toHAP(undefined, false);

  const info = AccessoryInfo.create(accessoryId);
  info.configVersion = 17;
  info.setupID = 'PLT1';
  const controllers = {};
  for (const [role, permission] of [['admin', 1], ['regular', 0]]) {
    const controllerId = randomUUID();
    const { publicKey, privateKey } = generateKeyPairSync('ed25519');
    const controllerPublic = publicKey.export({ format: 'der', type: 'spki' }).subarray(-32);
    const controllerSeed = privateKey.export({ format: 'der', type: 'pkcs8' }).subarray(-32);
    info.addPairedClient(controllerId, controllerPublic, permission);
    controllers[role] = {
      AccessoryPairingID: accessoryId,
      AccessoryLTPK: info.signPk.toString('hex'),
      iOSPairingId: controllerId,
      iOSDeviceLTSK: controllerSeed.toString('hex'),
      iOSDeviceLTPK: controllerPublic.toString('hex'),
      AccessoryIP: '127.0.0.1',
      Connection: 'IP',
    };
  }
  info.save();
  const identity = JSON.parse(readFileSync(join(persist, AccessoryInfo.persistKey(accessoryId)), 'utf8'));
  writeFileSync(join(output, 'fixture.json'), JSON.stringify({ accessories, identity }), { mode: 0o600 });
  writeFileSync(join(output, 'controllers.json'), JSON.stringify(controllers), { mode: 0o600 });
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
