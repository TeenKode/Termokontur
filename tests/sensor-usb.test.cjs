const {test}=require('node:test');
const assert=require('node:assert/strict');
const {webcrypto}=require('node:crypto');
if(!globalThis.crypto)globalThis.crypto=webcrypto;
const module_=()=>import('../termokontur/static/sensor-usb.mjs');
const enc=new TextEncoder();
function port(handler){
 let out;const p={closed:false,readable:new ReadableStream({start(c){out=c;}}),writable:new WritableStream({write(bytes){handler(JSON.parse(new TextDecoder().decode(bytes).trim().slice(6)),reply=>{const b=enc.encode('boot log\nTKRPC invalid-json\nTKRPC '+JSON.stringify(reply)+'\n');out.enqueue(b.slice(0,17));out.enqueue(b.slice(17));});}}),async open(){},async setSignals(){},async close(){this.closed=true;}};return p;
}
test('USB framing tolerates logs and fragmented responses, and releases the port',async()=>{
 const {SensorSerial}=await module_();const p=port((req,send)=>send({id:req.id,protocol:1}));
 const logs=[];const serial=new SensorSerial(p,100,line=>logs.push(line));
 await serial.open();assert.equal((await serial.request('hello')).protocol,1);assert.deepEqual(logs,['boot log']);
 await serial.close();assert.equal(p.closed,true);
});
test('USB errors and timeout do not report successful configuration',async()=>{
 const {SensorSerial}=await module_();let p=port((req,send)=>send({id:req.id,error:'write failed'}));let s=new SensorSerial(p,20);await s.open();await assert.rejects(s.request('configure'),/write failed/);await s.close();
 p=port(()=>{});s=new SensorSerial(p,20);await s.open();await assert.rejects(s.request('hello'),/Нет ответа платы/);await s.close();
});
test('COM console preserves command arguments and rejects malformed frames', async()=>{
 const {parseSerialCommand,SensorSerial}=await module_();
 assert.deepEqual(parseSerialCommand('  help '),{name:'help',args:{}});
 const request=parseSerialCommand('journal {"from_seq":31,"limit":8}');
 const serial=new SensorSerial(port((req,send)=>{
   assert.equal(req.cmd,'journal');assert.equal(req.from_seq,31);assert.equal(req.limit,8);
   send({id:req.id,records:[]});
 }),100);
 await serial.open();
 try {assert.deepEqual((await serial.request(request.name,request.args)).records,[]);}
 finally {await serial.close();}
 assert.throws(()=>parseSerialCommand('journal []'),/JSON-объект/);
 assert.throws(()=>parseSerialCommand('journal {'),/JSON-объект/);
 assert.throws(()=>parseSerialCommand(''),/Введите команду/);
});
test('USB identity rejects fingerprint substitution and a different physical board',async()=>{
 const {verifyIdentity}=await module_();const key=await crypto.subtle.generateKey({name:'ECDSA',namedCurve:'P-256'},true,['sign','verify']);const bytes=new Uint8Array(await crypto.subtle.exportKey('raw',key.publicKey));
 const hex=b=>Array.from(b,x=>x.toString(16).padStart(2,'0')).join('');const fp=hex(new Uint8Array(await crypto.subtle.digest('SHA-256',bytes)));
 const hello={protocol:1,public_key:hex(bytes),fingerprint:fp,hardware_id:'0123456789ab'};
 assert.equal(await verifyIdentity(hello,'0123456789ab'),fp);
 await assert.rejects(verifyIdentity({...hello,fingerprint:'0'.repeat(64)}),/Отпечаток/);
 await assert.rejects(verifyIdentity(hello,'1123456789ab'),/другой платы/);
});
function sdk(chip='ESP32-C3',flashSize=4096){
 const calls=[];return {calls,Transport:class{async disconnect(){calls.push('disconnect');}},ESPLoader:class{
 constructor(){this.chip={readMac:async()=> '01:23:45:67:89:ab'};}
 async main(){return chip;}async getFlashSize(){return flashSize;}async writeFlash(opts){calls.push('write');assert.equal(opts.eraseAll,true);assert.equal(opts.fileArray[0].address,0);assert.equal(opts.flashMode,'keep');assert.equal(opts.flashFreq,'keep');assert.equal(opts.flashSize,'keep');assert.deepEqual(Array.from(opts.fileArray[0].data,c=>c.charCodeAt(0)),Array.from(factoryBytes()));assert.equal(opts.calculateMD5Hash(opts.fileArray[0].data),'md5');opts.reportProgress(0,3,3);}
 async after(){calls.push('reset');}},md5:()=> 'md5'};
}
function factoryBytes(){
 const bytes=new Uint8Array(0x20000+256);
 bytes.set([0xe9,1,2,0x2f]);bytes[12]=5;bytes[0x20000]=0xe9;bytes[0x20000+12]=5;
 return bytes;
}
async function metadataFor(image){
 return {size:image.byteLength,sha256:Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256',image)),b=>b.toString(16).padStart(2,'0')).join('')};
}
test('factory flasher verifies download, chip and existing-board policy before erase',async()=>{
 const {flashFactory}=await module_();const image=factoryBytes().buffer;
 const metadata=await metadataFor(image);
 let lib=sdk();let progress=0;
 assert.equal(await flashFactory({},image,metadata,{sdk:lib,checkBoard:async mac=>assert.equal(mac,'0123456789ab'),progress:n=>progress=n,log(){}}),'0123456789ab');
 assert.deepEqual(lib.calls,['write','reset','disconnect']);assert.equal(progress,100);
 lib=sdk();await assert.rejects(flashFactory({},image,{...metadata,sha256:'0'.repeat(64)},{sdk:lib}),/Контрольная/);assert.deepEqual(lib.calls,[]);
 lib=sdk('ESP32-S3');await assert.rejects(flashFactory({},image,metadata,{sdk:lib,log(){}}),/ESP32-C3/);assert.deepEqual(lib.calls,['disconnect']);
 lib=sdk('ESP32-C3',2048);await assert.rejects(flashFactory({},image,metadata,{sdk:lib,log(){}}),/Flash/);assert.deepEqual(lib.calls,['disconnect']);
 lib=sdk();await assert.rejects(flashFactory({},image,metadata,{sdk:lib,log(){},checkBoard:async()=>{throw Error('registered');}}),/registered/);assert.deepEqual(lib.calls,['disconnect']);
});

test('factory flasher rejects valid-checksum but invalid headers before connecting',async()=>{
 const {flashFactory}=await module_();
 for(const [offset,value,pattern] of [[0,0,/заводской образ/],[12,0,/заводской образ/],[2,0,/параметры Flash/],[3,0x20,/параметры Flash/],[0x20000,0,/заводской образ/]]){
  const bytes=factoryBytes();bytes[offset]=value;const image=bytes.buffer;const lib=sdk();
  await assert.rejects(flashFactory({},image,await metadataFor(image),{sdk:lib,log(){}}),pattern);
  assert.deepEqual(lib.calls,[]);
 }
});

test('USB reconnect retries a busy port and verifies the re-enumerated board',async()=>{
 const {connectSensor}=await module_();
 const bytes=Uint8Array.from({length:65},(_,i)=>i===0?4:i);
 const hex=b=>Array.from(b,x=>x.toString(16).padStart(2,'0')).join('');
 const fingerprint=hex(new Uint8Array(await crypto.subtle.digest('SHA-256',bytes)));
 const hello={protocol:1,public_key:hex(bytes),fingerprint,hardware_id:'0123456789ab'};
 const busy={async open(){throw Error('busy');}};
 const replacement=port((req,send)=>send({...hello,id:req.id}));
 const wrong=port((req,send)=>send({...hello,hardware_id:'1123456789ab',id:req.id}));
 let scans=0;
 const result=await connectSensor(busy,{expectedHardware:hello.hardware_id,getPorts:async()=>++scans===1?[]:[wrong,replacement],attempts:3,timeout:30,delay:1});
 assert.equal(result.hello.hardware_id,hello.hardware_id);assert.equal(scans,2);assert.equal(wrong.closed,true);
 await result.serial.close();
});

test('factory seed changes only reserved partition and contains CRC-protected JSON',async()=>{
 const {factorySeedImage}=await module_();const bytes=factoryBytes();bytes.fill(255,0x12000,0x16000);
 const v=new DataView(bytes.buffer);v.setUint16(0x8000,0x50aa,true);bytes[0x8002]=1;bytes[0x8003]=0x41;
 v.setUint32(0x8004,0x12000,true);v.setUint32(0x8008,0x4000,true);bytes.set(new TextEncoder().encode('factory_setup'),0x800c);
 const settings={ssid:'Тест',factory_ticket:'a'.repeat(64)},out=factorySeedImage(bytes,settings),head=new DataView(out.buffer);
 assert.equal(head.getUint32(0x12000,true),0x31534b54);
 const length=head.getUint32(0x12004,true),payload=out.slice(0x1200c,0x1200c+length);
 assert.deepEqual(JSON.parse(new TextDecoder().decode(payload)),settings);
 assert.deepEqual(out.slice(0,0x12000),bytes.slice(0,0x12000));assert.deepEqual(out.slice(0x16000),bytes.slice(0x16000));
 let crc=0xffffffff;for(const b of payload){crc^=b;for(let i=0;i<8;i++)crc=(crc>>>1)^((crc&1)?0xedb88320:0);}
 assert.equal(head.getUint32(0x12008,true),(crc^0xffffffff)>>>0);
 assert.equal(bytes[0x12000],255);assert.throws(()=>factorySeedImage(out,settings),/чистый раздел/);
});


function serviceFactoryBytes(){
 const bytes=factoryBytes(),view=new DataView(bytes.buffer);
 bytes.fill(255,0x8000,0x9000);bytes.fill(255,0xf000,0x11000);
 const partitions=[
  ["nvs",1,2,0x9000,0x6000],["otadata",1,0,0xf000,0x2000],
  ["phy_init",1,1,0x11000,0x1000],["factory_setup",1,0x41,0x12000,0x4000],
  ["ota_0",0,0x10,0x20000,0x1c0000],["ota_1",0,0x11,0x1e0000,0x1c0000],
  ["datalog",1,0x40,0x3a0000,0x60000]
 ];
 partitions.forEach(([name,type,subtype,offset,size],index)=>{
  const pos=0x8000+index*32;bytes.fill(0,pos,pos+32);
  view.setUint16(pos,0x50aa,true);bytes[pos+2]=type;bytes[pos+3]=subtype;
  view.setUint32(pos+4,offset,true);view.setUint32(pos+8,size,true);
  bytes.set(new TextEncoder().encode(name),pos+12);
 });
 return bytes;
}
function serviceSdk({tableHash="md5",chip="ESP32-C3",size=4096,fail=false}={}){
 const calls=[];
 return {calls,md5:()=>"md5",Transport:class{async disconnect(){calls.push("disconnect");}},
 ESPLoader:class{
  constructor(){this.chip={readMac:async()=>"01:23:45:67:89:ab"};}
  async main(){return chip;}
  async getFlashSize(){return size;}
  async flashMd5sum(address,length){assert.equal(address,0x8000);assert.equal(length,0x1000);calls.push("layout");return tableHash;}
  async writeFlash(opts){
   calls.push("write");assert.equal(opts.eraseAll,false);
   assert.deepEqual(opts.fileArray.map(x=>[x.address,x.data.length]),[[0x20000,256],[0xf000,0x2000]]);
   assert.equal(opts.fileArray[0].data.charCodeAt(0),0xe9);
   assert.ok([...opts.fileArray[1].data].every(c=>c.charCodeAt(0)===255));
   assert.equal(opts.flashMode,"keep");assert.equal(opts.calculateMD5Hash(""),"md5");
   if(fail)throw Error("write failed");
   opts.reportProgress(0,256,256);opts.reportProgress(1,0x2000,0x2000);
  }
  async after(){calls.push("reset");}
 }};
}
test("service USB flash only writes OTA0 and boot selection, never erases bound sensor data",async()=>{
 const {flashExisting}=await module_();
 const image=serviceFactoryBytes().buffer,metadata=await metadataFor(image);
 const lib=serviceSdk();let progress=0;
 assert.equal(await flashExisting({},image,metadata,{sdk:lib,expectedHardware:"0123456789ab",progress:n=>progress=n}),"0123456789ab");
 assert.deepEqual(lib.calls,["layout","write","reset","disconnect"]);assert.equal(progress,100);
});
test("service USB rejects wrong board, wrong layout, corrupt bundle and failed writes",async()=>{
 const {flashExisting}=await module_();
 const bytes=serviceFactoryBytes(),image=bytes.buffer,metadata=await metadataFor(image);
 for(const [options,hardware,pattern,expected] of [
  [{}, "1123456789ab", /другая плата/, ["disconnect"]],
  [{tableHash:"wrong"}, "0123456789ab", /Разметка/, ["layout","disconnect"]],
  [{chip:"ESP32-S3"}, "0123456789ab", /ESP32-C3/, ["disconnect"]],
  [{size:2048}, "0123456789ab", /Flash/, ["disconnect"]],
  [{fail:true}, "0123456789ab", /повторной записи по USB.*write failed/, ["layout","write","disconnect"]]
 ]){
  const lib=serviceSdk(options);
  await assert.rejects(flashExisting({},image,metadata,{sdk:lib,expectedHardware:hardware}),pattern);
  assert.deepEqual(lib.calls,expected);
 }
 const lib=serviceSdk();
 await assert.rejects(flashExisting({},image,{...metadata,sha256:"0".repeat(64)},{sdk:lib,expectedHardware:"0123456789ab"}),/Контрольная/);
 const bad=bytes.slice();bad[0x8000+5]=0;
 await assert.rejects(flashExisting({},bad.buffer,await metadataFor(bad.buffer),{sdk:lib,expectedHardware:"0123456789ab"}),/таблица разделов/);
 assert.deepEqual(lib.calls,[]);
});

test('a stuck USB write is bounded, releases the port, and permits a fresh connection',async()=>{
 const {SensorSerial}=await module_();
 for(const how of ['silent','early-reply','disconnect','close']){
  let receive,locked=false,aborts=0,releases=0,opens=0,closed=0,started;
  const active=new Promise(resolve=>started=resolve);
  const p={
   async open(){
    ++opens;
    if(opens>1){
     const fresh=port((req,send)=>send({id:req.id,protocol:1}));
     this.readable=fresh.readable;this.writable=fresh.writable;return;
    }
    this.readable=new ReadableStream({start(c){receive=c;}});
    this.writable={getWriter(){
     assert.equal(locked,false);locked=true;
     return {
      write(bytes){
       if(how==='early-reply'){
        const request=JSON.parse(new TextDecoder().decode(bytes).trim().slice(6));
        receive.enqueue(enc.encode('TKRPC '+JSON.stringify({id:request.id})+'\n'));
       }
       started();
       return new Promise(()=>{});
      },
      abort(){aborts++;return new Promise(()=>{});},
      releaseLock(){assert.equal(locked,true);releases++;locked=false;}
     };
    }};
   },
   async setSignals(){},
   async close(){if(locked||this.readable.locked)throw Error('locked');closed++;}
  };
  let serial=new SensorSerial(p,30);await serial.open();
  const failure=assert.rejects(serial.request('hello'),/Нет ответа платы|USB-соединение закрыто/);
  await active;
  if(how==='disconnect')receive.close();
  if(how==='close')await serial.close();
  await failure;
  assert.equal(serial.pending.size,0);
  await serial.close();
  assert.deepEqual([aborts,releases,closed],[1,1,1]);
  serial=new SensorSerial(p,100);await serial.open();
  assert.equal((await serial.request('hello')).protocol,1);
  await serial.close();assert.equal(closed,2);
 }
});

test('onboarding retries wake-mode hello before setup; legacy no-mode still works',async()=>{
 const {connectSensor}=await module_();
 const bytes=Uint8Array.from({length:65},(_,i)=>i===0?4:i);
 const hex=b=>Array.from(b,x=>x.toString(16).padStart(2,'0')).join('');
 const hello={protocol:1,public_key:hex(bytes),hardware_id:'0123456789ab',
  fingerprint:hex(new Uint8Array(await crypto.subtle.digest('SHA-256',bytes)))};
 for(const modes of [[{mode:'wake'},{mode:'setup'}],[{delivery_test:true},{verified_setup:true}],[{}]]){
  let opens=0,closed=0;
  const commands=[];
  const p={async open(){
   const mode=modes[opens++];
   const transport=port((req,send)=>{commands.push(req.cmd);send({...hello,...mode,id:req.id});});
   this.readable=transport.readable;this.writable=transport.writable;
  },async setSignals(){},async close(){closed++;}};
  const {serial}=await connectSensor(p,{requireSetup:true,attempts:2,timeout:100,delay:1});
  assert.equal(opens,modes.length);
  assert.deepEqual(commands,modes.map(()=>'hello'));
  await serial.close();assert.equal(closed,opens);
 }
});
