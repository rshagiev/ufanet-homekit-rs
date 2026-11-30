// Offline migration of the existing Homebridge camera graph. Never copies pairing keys.
'use strict';

const { readFileSync, writeFileSync } = require('node:fs');
const { join, resolve } = require('node:path');
const { createHash } = require('node:crypto');

function capture(state, homebridge, hapRoot) {
  const json = (...segments) => JSON.parse(readFileSync(join(...segments), 'utf8'));
  const { bridge, platforms } = json(state, 'config.json');
  const { name, username, port, manufacturer, model, serialNumber, firmwareRevision } = bridge;
  if (port !== 51868 || !/^[0-9A-F]{2}(:[0-9A-F]{2}){5}$/.test(username)) {
    throw new Error('Unexpected camera bridge');
  }
  const suffix = username.replaceAll(':', '');
  const { configHash, configVersion, displayName } = json(state, 'persist', `AccessoryInfo.${suffix}.json`);
  const ids = json(state, 'persist', `IdentifierCache.${suffix}.json`).cache;
  const cache = json(state, 'accessories', 'cachedAccessories');
  const cameras = platforms.find(row => row.platform === 'Camera-ffmpeg').cameras.map(row => ({
    name: row.name,
    ref: row.serialNumber,
    doorbell: row.doorbell,
    microphone: !!row.videoConfig.returnAudioTarget,
    audio: row.videoConfig.audio,
    maxStreams: row.videoConfig.maxStreams,
  }));
  return {
    bridge: { name, username, port, manufacturer, model, serialNumber, firmwareRevision },
    config: { configHash, configVersion, displayName },
    ids,
    cache,
    cameras,
    versions: { hb: json(homebridge, 'package.json').version, hap: json(hapRoot, 'package.json').version },
  };
}

async function exportLayout(snapshot, root) {
  const hap = require(root);
  const { Accessory, Bridge, Characteristic: C, Service: S, uuid } = hap;
  const { AccessoryInfo } = require(join(root, 'dist/lib/model/AccessoryInfo.js'));
  const { bridge, config, ids, cache, cameras, versions } = snapshot;
  if (bridge.port !== 51868 || !/^[0-9A-F]{2}(:[0-9A-F]{2}){5}$/.test(bridge.username) ||
      versions.hb !== '2.5.0' || hap.HAPLibraryVersion() !== versions.hap ||
      !Number.isInteger(config.configVersion) || !/^[a-f0-9]{40}$/.test(config.configHash)) {
    throw new Error('Unexpected camera bridge version or metadata');
  }
  if (cache.length !== 2 || cameras.length !== 2 || new Set(cameras.map(row => row.ref)).size !== 2 ||
      cameras.some(row => !/^[0-9a-f]{12}$/.test(row.ref) || !row.doorbell || !row.audio || row.maxStreams !== 1)) {
    throw new Error('Expected the two paired camera and doorbell accessories');
  }

  const layout = new Bridge(bridge.name, uuid.generate('HomeBridge'));
  const info = layout.getService(S.AccessoryInformation);
  if (config.displayName) info.setCharacteristic(C.Name, config.displayName);
  info.setCharacteristic(C.Manufacturer, bridge.manufacturer || 'homebridge.io');
  info.setCharacteristic(C.Model, bridge.model || 'homebridge');
  info.setCharacteristic(C.SerialNumber, bridge.serialNumber || bridge.username);
  info.setCharacteristic(C.FirmwareRevision, bridge.firmwareRevision || versions.hb);
  layout.addService(S.ProtocolInformation).setCharacteristic(C.Version, '1.1.0');

  const mapped = new Map();
  for (const row of cache) {
    if (row.plugin !== 'homebridge-camera-ffmpeg' || row.platform !== 'Camera-ffmpeg') {
      throw new Error('Unexpected cached accessory on the camera bridge');
    }
    const accessory = Accessory.deserialize(row);
    const serial = accessory.getService(S.AccessoryInformation).getCharacteristic(C.SerialNumber).value;
    const camera = cameras.find(entry => entry.ref === serial);
    if (!camera || mapped.has(serial) || camera.name !== accessory.displayName ||
        !accessory.getService(S.Doorbell)?.isPrimaryService ||
        !accessory.getService(S.CameraRTPStreamManagement) ||
        !!accessory.getService(S.Speaker) !== camera.microphone ||
        !accessory.getService(S.Microphone)) {
      throw new Error('Cached camera capabilities differ from the active configuration');
    }
    const stream = accessory.getService(S.CameraRTPStreamManagement);
    stream.setCharacteristic(C.SetupEndpoints, 'AgEC');
    stream.setCharacteristic(C.SelectedRTPStreamConfiguration, 'AQMCAQI=');
    const doorbell = accessory.getService(S.Doorbell).getCharacteristic(C.ProgrammableSwitchEvent);
    doorbell.updateValue(null);
    layout.addBridgedAccessory(accessory);
    mapped.set(serial, { accessory, microphone: camera.microphone });
  }
  function existingID(key) {
    const id = ids[key];
    if (!Number.isSafeInteger(id) || id <= 0) throw new Error('Missing assigned camera HAP ID');
    return id;
  }
  layout._assignIDs({
    getAID: existingID,
    getIID: (name, service, subtype, characteristic) =>
      existingID([name, service, subtype, characteristic].filter(Boolean).join('|')),
  });
  const canonical = AccessoryInfo.canonicalizeConfiguration(layout.internalHAPRepresentation(false));
  const computed = createHash('sha1').update(JSON.stringify(canonical)).digest('hex');
  if (computed !== config.configHash) throw new Error('Camera graph differs from the published configuration hash');

  const cameraByAid = {};
  for (const [ref, entry] of mapped) {
    cameraByAid[entry.accessory.aid] = { ref, microphone: entry.microphone };
  }
  return {
    username: bridge.username,
    port: bridge.port,
    configuration: config.configVersion,
    graph_sha1: computed,
    cameras: cameraByAid,
    accessories: await layout.toHAP(undefined, false),
  };
}

async function main() {
  const [mode, first, second, output] = process.argv.slice(2);
  if (!(first && second && output)) {
    throw new Error('Usage: export.cjs capture STATE HOMEBRIDGE OUTPUT | snapshot SNAPSHOT HAP_NODEJS OUTPUT');
  }
  let snapshot;
  let root;
  if (mode === 'capture') {
    const homebridge = resolve(second);
    root = join(homebridge, 'node_modules', '@homebridge', 'hap-nodejs');
    snapshot = capture(resolve(first), homebridge, root);
  } else if (mode === 'snapshot') {
    root = resolve(second);
    snapshot = JSON.parse(readFileSync(first, 'utf8'));
  } else {
    throw new Error('Expected capture or snapshot');
  }
  const graph = await exportLayout(snapshot, root);
  writeFileSync(output, JSON.stringify(graph), { flag: 'wx', mode: 0o600 });
}

if (require.main === module) {
  main().catch(error => {
    console.error('Camera bridge layout: ' + error.message);
    process.exitCode = 1;
  });
}
