"""Real panel/API + simulated USB/P-256 board. Does not flash physical hardware."""
from pathlib import Path
import importlib.util
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time

import httpx
from playwright.sync_api import expect, sync_playwright

ROOT=Path(__file__).resolve().parents[1]
SCREENSHOTS=Path(tempfile.gettempdir())
sys.path.insert(0,str(ROOT))
SIMULATED_USB=r'''(() => {
 const key=crypto.subtle.generateKey({name:'ECDSA',namedCurve:'P-256'},true,['sign','verify']);
 const hex=b=>Array.from(b,x=>x.toString(16).padStart(2,'0')).join('');
 const der=raw=>{const data=new Uint8Array(raw);const integer=part=>{let a=Array.from(part);while(a.length>1&&a[0]===0)a.shift();if(a[0]&128)a.unshift(0);return [2,a.length,...a];};const r=integer(data.slice(0,32)),s=integer(data.slice(32));return new Uint8Array([48,r.length+s.length,...r,...s]);};
 let port;
 async function sendTestSample(fixture,seq,bootId,repeat) {
   const record={seq,boot_id:bootId,uptime_s:seq*10,measured_at:Math.floor(Date.now()/1000),time_quality:'rtc',temperature:21.5,humidity:44.2,battery_mv:3950,interval_s:1800,error:''};
   fixture.pending.push(record);
   window.emitSensorLog(['TK WIFI attempt=connect']);
   if(seq===1)window.emitSensorLog(['SENSOR: sht4x attempt 1/3 failed: error=2 io_status=263',
     'HTTPS: /api/sensors/bootstrap failed at response_headers (open=ESP_OK, HTTP -1)',
     'HTTPS: retry 2/3 for /api/sensors/bootstrap, remaining=32000 ms']);
   window.emitSensorLog(['TK MEASURE '+JSON.stringify({...record,attempts:seq===1?2:1})]);
   if(seq===2){
     window.emitSensorLog(['TK NET stage=tcp result=failed dns_ms=1 tcp_ms=1000 tls_ms=-1',
       'HTTPS: /api/sensors/devices/tk-fixture/sync failed at open (open=ESP_ERR_HTTP_CONNECT, HTTP 0)',
       `TK SYNC result=failed ack_seq=${fixture.ack} error=https_sync_failed`]);
   }else{
     const reply=await fetch('/api/sensors/devices/'+fixture.id+'/sync',{
       method:'POST',headers:{'Content-Type':'application/json',Authorization:'Bearer '+fixture.token},
       body:JSON.stringify({model:'c3-sht40-v1',sensor_type:'sht4x',firmware:'1.5.0',records:fixture.pending,
         next_seq:seq+1,lost:0,rssi:-55,battery_mv:3950,config_version:1,boots:1})});
     if(!reply.ok)throw Error(await reply.text());
     fixture.ack=(await reply.json()).ack_seq;
     fixture.pending=[];
     window.emitSensorLog(['TK NET stage=tls result=ok dns_ms=1 tcp_ms=10 tls_ms=21',
       `TK SYNC result=ok ack_seq=${fixture.ack} error=-`]);
   }
   if(repeat)setTimeout(()=>window.emitSensorLog(['TK READY uart0=1 usb=0 window_ms=350']),100);
 }
 Object.defineProperty(navigator,'serial',{value:{requestPort:async options=>{
  if(window.simCancel)throw new DOMException('Dismissed','NotFoundError');
  window.simSerialOptions=options;
  window.simSerialCommands=[];
  port={async open(){const self=this;this.readable=new ReadableStream({start(c){self.rx=c;}});this.writable=new WritableStream({async write(value){
   const req=JSON.parse(new TextDecoder().decode(value).trim().slice(6));let response={id:req.id};const pair=await key;
   window.simSerialCommands.push(req.cmd);
   const publicBytes=new Uint8Array(await crypto.subtle.exportKey('raw',pair.publicKey));const fp=hex(new Uint8Array(await crypto.subtle.digest('SHA-256',publicBytes)));
   if(req.cmd==='hello'){
    Object.assign(response,{protocol:1,public_key:hex(publicBytes),fingerprint:window.simWrongFingerprint?'0'.repeat(64):fp,hardware_id:'0123456789ab',sensor_type:'sht4x',firmware:window.simDebugFirmware||'0.1.5',pending_records:false,verified_setup:true});
    if(window.simSetupModes?.length)response.mode=window.simSetupModes.shift();
    if(!window.simOmitProvisioned)response.provisioned=Boolean(window.savedUSB);
    if(window.simDelivery)Object.assign(response,{hardware_id:'4423456789ab',delivery_test:true,delivery_stats:true,provisioned:true});
   }
   else if(req.cmd==='delivery_test'){
     const fixture=window.simDelivery,seq=fixture.next++,bootId='00000000000000a1';
     Object.assign(response,{seq,boot_id:bootId});
     setTimeout(()=>void sendTestSample(fixture,seq,bootId,req.repeat),0);
   }
   else if(req.cmd==='sign')response.signature=hex(der(await crypto.subtle.sign({name:'ECDSA',hash:'SHA-256'},pair.privateKey,new TextEncoder().encode(req.message))));
   else if(req.cmd==='configure'){if(window.simSaveFailure){response.error='NVS test failure';}else{window.savedUSB=req;response.saved=true;response.verified=true;}}
   else if(req.cmd==='verify_configuration'){Object.assign(response,{verified:true,device:window.savedUSB.device,sensor_type:window.savedUSB.sensor_type,config:window.savedUSB.config});}
   else if(req.cmd==='finish_setup'){response.finished=true;window.simFinished=true;}
   else if(req.cmd==='test_measurement')Object.assign(response,{temperature:21.5,humidity:44.2,battery_mv:3950,sensor_error:''});
   else if(req.cmd==='setup_wifi')Object.assign(response,{ssid:'Termokontur-1234',password:' Wi-Fi <demo> & pass  '});
   else if(req.cmd==='arm_boot_debug'){
      window.simBootRequest=req;
      response.duration_s=req.duration_s||300;
      if(window.simDebugFirmware)Object.assign(response,{continuous:req.continuous,send_now:req.send_now,preserve_schedule:req.preserve_schedule});
      window.simBootArmed=true;
    }
   else if(req.cmd==='status')Object.assign(response,{wake_source:'timer',rtc_state:'retained'});
   const bytes=new TextEncoder().encode('startup log\nSETUP password: masked-test-password\nTKRPC '+JSON.stringify(response)+'\n');self.rx.enqueue(bytes.slice(0,19));self.rx.enqueue(bytes.slice(19));
  } });},async setSignals(){},async close(){}};return port;
 }}});
 window.simPressBoot=()=>{
  if(!window.simBootArmed)throw Error('BOOT debug is inactive');
  if(!window.simBootRequest?.continuous)window.simBootArmed=false;
  const local=window.simBootRequest?.send_now===false;
  port.rx.enqueue(new TextEncoder().encode(local?'TK DEBUG_MEASURE {"temperature":22.1,"humidity":43.2,"battery_mv":3950,"error":""}\nBOOT: Пробный замер выведен в журнал USB, без сохранения и отправки.\n':'BOOT: Сервер подтвердил получение замера.\n'));
 };
 window.emitSensorLog=lines=>port.rx.enqueue(new TextEncoder().encode(lines.join('\n')+'\n'));
 window.radioConnect=async()=>{
  const pair=await key;const raw=new Uint8Array(await crypto.subtle.exportKey('raw',pair.publicKey));const ident={public_key:hex(raw),hardware_id:'0123456789ab',sensor_type:window.savedUSB.sensor_type,firmware:'0.1.5'};
  const post=async(path,body)=>{const r=await fetch(path,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});if(!r.ok)throw Error(await r.text());return r.json();};
  const challenge=await post('/api/sensors/auth/challenge',ident);
  const signature=hex(der(await crypto.subtle.sign({name:'ECDSA',hash:'SHA-256'},pair.privateKey,new TextEncoder().encode(challenge.message))));
  const authorized=await post('/api/sensors/auth/prove',{...ident,challenge:challenge.challenge,signature,...(window.savedUSB.factory_ticket?{setup_ticket:window.savedUSB.factory_ticket}:{})});
  const record={seq:1,boot_id:'0000000000000001',uptime_s:60,measured_at:Math.floor(Date.now()/1000)-10,time_quality:'rtc',temperature:21.5,humidity:null,battery_mv:3950,interval_s:60,error:''};
  const reply=await fetch('/api/sensors/devices/'+authorized.device_id+'/sync',{method:'POST',headers:{'Content-Type':'application/json',Authorization:'Bearer '+authorized.token},body:JSON.stringify({model:'c3-sht40-v1',sensor_type:ident.sensor_type,firmware:'0.1.5',records:[record],next_seq:2,lost:0,rssi:-55,battery_mv:3950,config_version:window.savedUSB.config.version,boots:1})});
  if(!reply.ok)throw Error(await reply.text());return reply.json();
 };
})();'''


def verify_log_follow(page, log_id, emit):
    log = page.locator(f"#{log_id}")
    page.evaluate(emit, [f"Проверка журнала {index}" for index in range(1, 51)])
    expect(log).to_contain_text("Проверка журнала 50")
    at_end = "el=>el.scrollHeight > el.clientHeight && el.scrollHeight-el.clientHeight-el.scrollTop <= 2"
    assert log.evaluate(at_end)

    log.evaluate("el=>{el.scrollTop=0;}")
    page.evaluate(emit, ["Строка во время чтения"])
    expect(log).to_contain_text("Строка во время чтения")
    assert log.evaluate("el=>el.scrollTop") == 0

    page.locator(f"#{log_id}-end").click()
    assert log.evaluate(at_end)
    page.evaluate(emit, ["Строка после возврата к концу"])
    expect(log).to_contain_text("Строка после возврата к концу")
    assert log.evaluate(at_end)


spec=importlib.util.spec_from_file_location('onboarding_fixture',ROOT/'tests/test_sensor_onboarding.py')
fixtures=importlib.util.module_from_spec(spec);spec.loader.exec_module(fixtures)
with tempfile.TemporaryDirectory(prefix='sensor-onboard-ui-') as tmp:
    version = fixtures.__version__
    asset = Path(tmp) / 'firmware' / f'{version}.zip'
    asset.parent.mkdir()
    supplied_bundle = os.getenv('TEST_FIRMWARE_BUNDLE')
    asset.write_bytes(Path(supplied_bundle).read_bytes() if supplied_bundle else fixtures.kit(version))
    with socket.socket() as sock:sock.bind(('127.0.0.1',0));port=sock.getsockname()[1]
    env={**os.environ,'TERMOKONTUR_DB':str(Path(tmp)/'test.sqlite3'),
         'TERMOKONTUR_SECRET':'usb-browser-test-secret-at-least-32-characters',
         'TERMOKONTUR_ADMIN_PASSWORD':'browser-test-password'}
    spec_tls=importlib.util.spec_from_file_location('tls_fixture',ROOT/'tests/test_tls.py')
    tls_fixtures=importlib.util.module_from_spec(spec_tls);spec_tls.loader.exec_module(tls_fixtures)
    certificate,key=tls_fixtures.pair("localhost")
    cert_path,key_path=Path(tmp)/'cert.pem',Path(tmp)/'key.pem'
    cert_path.write_bytes(certificate);key_path.write_bytes(key)
    env['TERMOKONTUR_SENSOR_CA_FILE']=str(cert_path)
    with open(Path(tmp)/'server.log','w+') as log:
        server=subprocess.Popen([sys.executable,'-m','uvicorn','termokontur.app:app','--host','127.0.0.1','--port',str(port),'--ssl-certfile',str(cert_path),'--ssl-keyfile',str(key_path)],cwd=ROOT,env=env,stdout=log,stderr=log)
        base=f'https://127.0.0.1:{port}'
        try:
            for _ in range(100):
                try:
                    if httpx.get(base+'/health',trust_env=False,verify=False).is_success:break
                except httpx.HTTPError:pass
                time.sleep(.1)
            else:log.seek(0);raise RuntimeError(log.read())
            with httpx.Client(base_url=base,trust_env=False,verify=False) as api,sync_playwright() as pw:
                assert api.post('/api/login',json={'password':'browser-test-password'}).status_code==200
                room=api.post('/api/rooms',json={'building':'Демо: школа','name':'Кабинет 101'}).json()
                assert api.post('/api/sensors/installer',files={'file':('demo.zip',fixtures.kit('0.1.5'))}).status_code==200
                browser=pw.chromium.launch(executable_path=os.getenv('CHROMIUM_PATH') or shutil.which('chromium'),headless=True,args=['--no-sandbox'])
                page=browser.new_page(ignore_https_errors=True,viewport={'width':1440,'height':1100},locale='ru-RU')
                errors=[];requests=[]
                page.on('pageerror',lambda error:errors.append(str(error)))
                page.on('request',lambda r:requests.append((r.url,r.post_data)) if r.post_data else None)
                page.add_init_script(SIMULATED_USB)
                # The ROM transfer is simulated; the controller still downloads the real API image.
                real=(ROOT/'termokontur/static/sensor-usb.mjs').read_text()
                page.route('**/static/test-real-sensor-usb.mjs',lambda route:route.fulfill(content_type='text/javascript',body=real))
                wrapper='''export * from './test-real-sensor-usb.mjs';
                export async function flashFactory(port,image,metadata,callbacks){
                  if(image.byteLength!==metadata.size)throw Error('size mismatch');
                  await callbacks.checkBoard('0123456789ab');
                  if(callbacks.prepareSettings)window.savedUSB=await callbacks.prepareSettings('0123456789ab');
                  window.emitFlashLog=lines=>lines.forEach(callbacks.log);
                  await new Promise(resolve=>{
                    window.finishFlash=resolve;
                    callbacks.log('Тестовая запись прошивки');
                  });
                  callbacks.progress(100);window.simFlashed=true;return '0123456789ab';
                }'''
                page.route('**/static/sensor-usb.mjs',lambda route:route.fulfill(content_type='text/javascript',body=wrapper))
                page.goto(base);page.fill('#password','browser-test-password');page.click('#login-form button[type="submit"]')
                try:
                    page.wait_for_selector('#app-root',state='visible')
                except Exception as exc:
                    log.seek(0)
                    raise AssertionError(f"Login failed: {page.locator('#login-error').inner_text()}; JS errors: {errors}; server: {log.read()[-5000:]}") from exc
                # Real panel design regression: navigate every existing route and keep
                # the original USB/API tests below, using the same authenticated session.
                expect(page.locator("#tk-attention-items")).to_contain_text("Кабинет 101")
                expect(page.locator("#tk-attention-count")).to_have_text("1")
                page.locator("#tk-attention-items button").first.click()
                expect(page.locator("#overview-status")).to_have_value("missing")
                expect(page.locator("#search-rooms")).to_have_value("Кабинет 101")
                page.locator('[data-overview-status=""]').click()
                assert page.evaluate('''async () => {
                    const fonts=await Promise.all([document.fonts.load('600 16px Manrope','Термоконтур'),document.fonts.load('400 13px "JetBrains Mono"','Температура 22.4')]);
                    return fonts.every(group=>group.length>0&&group.every(face=>face.status==='loaded'));
                }''')
                assert page.locator('.sidebar .brand-icon').evaluate('img=>img.complete&&img.naturalWidth>0')
                original_size=page.viewport_size
                page.set_viewport_size({"width":1440,"height":900})
                page.evaluate("window.termokonturTheme.setPreference('dark')")
                assert page.evaluate("getComputedStyle(document.documentElement).getPropertyValue('--tk-bg').trim()") == '#10161c'
                collapse=page.locator('#tk-collapse')
                collapse.click()
                expect(collapse).to_have_attribute('aria-pressed','true')
                collapse.click()
                expect(collapse).to_have_attribute('aria-pressed','false')
                for mode in ('light','dark'):
                    page.evaluate("(mode)=>window.termokonturTheme.setPreference(mode)",mode)
                    for width in (320,390,768,1024,1366,1920):
                        page.set_viewport_size({"width":width,"height":900})
                        for tab in ('overview','readings','rooms','reports','staff','sensors','settings'):
                            if width<1024:
                                page.locator('#navigation-toggle').click()
                            page.locator(f'[data-tab="{tab}"]').click()
                            expect(page.locator(f'#view-{tab}')).to_be_visible()
                            assert page.evaluate('document.documentElement.scrollWidth <= innerWidth+1'), (mode,width,tab)
                            if width==1920:
                                caps={'overview':1280,'readings':1000,'rooms':1180,'reports':1180,'staff':900,'sensors':1280,'settings':1180}
                                assert page.locator(f'#view-{tab}').bounding_box()['width'] <= caps[tab]+1, (mode,tab)
                                assert page.locator(f'#view-{tab} .table-scroll').evaluate_all(
                                    'els=>els.filter(el=>el.getClientRects().length).every(el=>el.getBoundingClientRect().right<=innerWidth+1)'), (mode,tab)
                                page.screenshot(path=SCREENSHOTS/f'termokontur-sensors-width-{mode}-{tab}.png')
                            if width==1366 or width==390:
                                if tab=="sensors":
                                    expect(page.locator("#sensor-state")).not_to_have_text("Загружаем датчики…")
                                if tab=="overview":
                                    expect(page.locator("#history-content")).to_be_visible()
                                page.evaluate("window.scrollTo(0,0)")
                                page.screenshot(path=SCREENSHOTS/f'termokontur-sensors-design-{mode}-{width}-{tab}.png')
                # Audit all settings subpages and representative dialogs, without submitting forms.
                categories=('summary','general','calendar','notifications','appearance','max','sensors','backups','security','access','tls','updates')
                for mode in ('light','dark'):
                    page.evaluate("(mode)=>window.termokonturTheme.setPreference(mode)",mode)
                    for width in (390,1366):
                        page.set_viewport_size({'width':width,'height':900})
                        for category in categories:
                            if width<=900:
                                page.select_option('#settings-category',category)
                            else:
                                page.locator(f'.settings-navigation [data-settings-target="{category}"]').click()
                            expect(page.locator(f'[data-settings-view="{category}"]')).to_be_visible()
                            assert page.evaluate('document.documentElement.scrollWidth<=innerWidth+1'), (mode,width,category)
                            page.evaluate("window.scrollTo(0,0)")
                            page.screenshot(path=SCREENSHOTS/f'termokontur-sensors-settings-{mode}-{width}-{category}.png')
                        for tab,opener,dialog,closer in (
                            ('rooms','#add-room','#room-dialog','#room-dialog button[value="cancel"]'),
                            ('rooms','#bulk-rooms','#bulk-dialog','#cancel-bulk'),
                            ('rooms','#bulk-max-codes','#max-codes-dialog','#cancel-max-codes'),
                            ('readings','#add-reading','#reading-dialog','#reading-dialog button[value="cancel"]'),
                            ('sensors','#sensor-add','#sensor-add-dialog','#sensor-add-close'),
                            ('sensors','#sensor-defaults-open','#sensor-defaults-dialog','#sensor-defaults-close'),
                            ('sensors','#sensor-usb-open','#sensor-usb-dialog','#usb-close'),
                        ):
                            if width<1024:
                                page.click('#navigation-toggle')
                            page.click(f'[data-tab="{tab}"]')
                            page.click(opener)
                            modal=page.locator(dialog)
                            expect(modal).to_be_visible()
                            assert modal.evaluate('el=>el.scrollWidth<=el.clientWidth+1'), (mode,width,dialog)
                            page.screenshot(path=SCREENSHOTS/f'termokontur-sensors-dialog-{mode}-{width}-{dialog[1:]}.png')
                            page.locator(closer).first.click()
                            expect(modal).to_be_hidden()
                        if width<1024:
                            page.click('#navigation-toggle')
                        page.click('[data-tab="settings"]')
                # Effective 200% desktop zoom: reflow at half the 1440px CSS viewport.
                page.set_viewport_size({'width':720,'height':550})
                for mode in ('light','dark'):
                    page.evaluate("(mode)=>window.termokonturTheme.setPreference(mode)",mode)
                    for tab in ('overview','readings','rooms','reports','staff','sensors','settings'):
                        page.click('#navigation-toggle')
                        page.locator(f'[data-tab="{tab}"]').focus()
                        page.keyboard.press('Enter')
                        expect(page.locator(f'#view-{tab}')).to_be_visible()
                        assert page.evaluate('document.documentElement.scrollWidth<=innerWidth+1'), (mode,tab)
                page.set_viewport_size(original_size)
                page.evaluate("window.termokonturTheme.setPreference('light')")
                page.click('[data-tab="settings"]')
                # Select the actual appearance navigation by its visible label.
                page.get_by_role('button',name='Внешний вид',exact=True).click()
                page.select_option('#tk-density','compact')
                assert page.evaluate("document.documentElement.dataset.density") == 'compact'
                assert page.evaluate("localStorage.getItem('termokontur-density')") == 'compact'
                page.select_option('#tk-density','normal')
                page.click('[data-tab="rooms"]')
                room_table=page.locator('.rooms-table')
                room_table.locator('thead th').first.locator('button').click()
                expect(room_table.locator('thead th').first).to_have_attribute('aria-sort','ascending')
                room_table.locator('thead th').first.locator('button').click()
                expect(room_table.locator('thead th').first).to_have_attribute('aria-sort','descending')
                room_tools=page.locator('#view-rooms .tk-table-tools')
                room_tools.locator('summary').click()
                room_tools.locator('input[type="checkbox"]').first.uncheck()
                expect(room_table.locator('thead th').nth(2)).to_be_hidden()
                room_tools.get_by_role('button',name='Сбросить').click()
                expect(room_table.locator('thead th').nth(2)).to_be_visible()
                expect(room_table.locator('thead th').first).to_have_attribute('aria-sort','none')
                # Stress the actual table controller with 500 DOM rows, not real school records.
                page.evaluate("""() => {
                    const body=document.querySelector('#rooms-table');
                    const rows=[];
                    for(let n=500;n>=1;n--){
                        const row=document.createElement('tr');row.dataset.tkStress='1';
                        for(const value of ['Тест '+n,'Тестовый корпус',String(n%5),'Класс','20–24','—','—']){
                            const cell=document.createElement('td');cell.textContent=value;row.append(cell);
                        }
                        rows.push(row);
                    }
                    body.append(...rows);
                }""")
                expect(room_tools.locator('.tk-row-count')).to_have_text('501')
                room_table.locator('thead th').first.locator('button').click()
                expect(room_table.locator('tbody tr[data-tk-stress]').first).to_contain_text('Тест 1')
                room_table.locator('thead th').first.locator('button').click()
                expect(room_table.locator('tbody tr[data-tk-stress]').first).to_contain_text('Тест 500')
                assert page.evaluate("document.documentElement.scrollWidth<=innerWidth+1")
                page.screenshot(path=SCREENSHOTS/'termokontur-sensors-stress-500-rooms.png')
                page.evaluate("document.querySelectorAll('[data-tk-stress]').forEach(row=>row.remove())")
                room_tools.get_by_role('button',name='Сбросить').click()
                expect(room_tools.locator('.tk-row-count')).to_have_text('1')
                # Exercise the shared renderer with gaps and keyboard navigation.
                page.evaluate("""() => {
                    const frame=document.createElement('div');frame.id='tk-chart-test';frame.style.cssText='position:relative;width:520px;max-width:100%';
                    const canvas=document.createElement('canvas');canvas.style.cssText='width:100%;height:240px;display:block';
                    frame.append(canvas);document.querySelector('#view-rooms').append(frame);
                    renderTrend(canvas,{points:Array.from({length:20},(_,i)=>({label:String(i+1)})),series:[{name:'Тест',unit:'°C',color:'#984516',values:Array.from({length:20},(_,i)=>i===18?null:20+i/10)}]});
                }""")
                chart=page.locator('#tk-chart-test')
                chart.locator('select').select_option('7')
                chart.locator('canvas').focus()
                page.keyboard.press('Home')
                expect(chart.locator('.tk-chart-live')).to_contain_text('14;')
                page.keyboard.press('End')
                expect(chart.locator('.tk-chart-live')).to_contain_text('20;')
                page.keyboard.press('ArrowLeft')
                expect(chart.locator('.tk-chart-live')).to_contain_text('нет данных')
                page.evaluate("document.getElementById('tk-chart-test').remove()")
                page.click('[data-tab="sensors"]')
                expect(page.locator('#tk-sensor-empty')).to_be_visible()
                page.select_option('#tk-sensor-view','table')
                expect(page.locator('#tk-sensor-table')).to_be_visible()
                expect(page.locator('#sensor-cards')).to_be_hidden()
                page.select_option('#tk-sensor-view','cards')
                expect(page.locator('#tk-sensor-table')).to_be_hidden()
                assert page.locator('#sensor-cards').evaluate('el=>!el.hidden')
                firmware_url = f'/api/sensors/firmware/bundled/{version}'
                expect(page.locator('#sensor-bundled-status')).to_contain_text(version)
                with page.expect_download() as download:
                    page.click('#sensor-c3-ota-file')
                assert download.value.suggested_filename == f'termokontur-esp32-c3-{version}.bin'
                # Import the actual vendored SDK under the application's CSP.
                assert page.evaluate("async()=>typeof (await import('/static/vendor/esptool.bundle.js')).ESPLoader")=='function'
                page.click('#sensor-defaults-open')
                defaults = page.locator('#sensor-defaults-dialog')
                expect(defaults).to_be_visible()
                defaults.locator('[name="sensor_type"]').select_option('ds18b20')
                defaults.locator('[name="ssid"]').fill('School-IoT-2.4G')
                defaults.locator('[name="password"]').fill('SchoolPassDemo2026')
                defaults.locator('[name="dns_primary"]').fill('10.1.1.10')
                defaults.locator('[name="dns_secondary"]').fill('10.1.1.11')
                defaults.locator('[name="measure_s"]').fill('75')
                defaults.locator('[name="send_s"]').fill('600')
                defaults.locator('[name="cool_s"]').fill('300')
                defaults.get_by_role('button',name='Сохранить').click()
                expect(defaults).to_be_hidden()
                page.click('#sensor-usb-open');page.wait_for_selector('#sensor-usb-dialog',state='visible')
                expect(page.locator('#usb-firmware')).to_have_value(f'{firmware_url}/esp32-c3-factory.bin')
                expect(page.locator('#usb-firmware option')).to_have_count(2)
                page.fill('#usb-name','Демо: USB-датчик')
                expect(page.locator('#usb-type')).to_have_value('ds18b20')
                expect(page.locator('#usb-ssid')).to_have_value('School-IoT-2.4G')
                expect(page.locator('#usb-wifi-password')).to_have_value('SchoolPassDemo2026')
                expect(page.locator('#usb-dns-primary')).to_have_value('10.1.1.10')
                expect(page.locator('#usb-dns-secondary')).to_have_value('10.1.1.11')
                page.locator('#sensor-usb-form details summary').click()
                expect(page.locator('#sensor-usb-form [name="measure_s"]')).to_have_value('75')
                page.fill('#sensor-usb-form input[name="measure_s"]','60')
                expect(page.locator('#usb-config-fields input[name="wifi_min_mv"]')).to_have_value('0')
                expect(page.locator('#usb-config-fields input[name="ota_min_mv"]')).to_have_value('3600')
                page.fill('#usb-config-fields input[name="cutoff_mv"]','3200')
                page.fill('#usb-config-fields input[name="wifi_min_mv"]','3100')
                page.fill('#usb-config-fields input[name="ota_min_mv"]','0')
                page.locator('#sensor-usb-form details summary').click()
                page.check('#usb-new-board')
                # The chooser is asynchronous: prevent a second setup before it closes.
                page.evaluate("""() => {
                    window.originalRequestPort = navigator.serial.requestPort;
                    window.portRequests = 0;
                    navigator.serial.requestPort = () => new Promise((resolve, reject) => {
                        window.portRequests++; window.rejectPort = reject;
                    });
                }""")
                page.click('#usb-flash')
                expect(page.locator('#usb-flash')).to_be_disabled()
                expect(page.locator('#usb-configure')).to_be_disabled()
                expect(page.locator('#usb-close')).to_be_disabled()
                page.evaluate('usbRun(true)')
                assert page.evaluate('window.portRequests') == 1
                page.evaluate("window.rejectPort(new DOMException('Dismissed', 'NotFoundError'))")
                expect(page.locator('#usb-flash')).to_be_enabled()
                expect(page.locator('#usb-close')).to_be_enabled()
                page.evaluate('navigator.serial.requestPort = window.originalRequestPort')
                page.locator('#sensor-usb-dialog').evaluate('el=>el.scrollTop=0');page.screenshot(path=SCREENSHOTS/'termokontur-usb-setup-desktop.png')
                if '--screenshots' in sys.argv:
                    page.screenshot(path=str(ROOT/'docs/sensors/images/10-usb-setup.jpg'),type='jpeg',quality=85)
                page.evaluate('window.simSaveFailure=true;window.simSetupModes=["wake","setup"]')
                page.click('#usb-configure')
                expect(page.locator('#usb-status')).to_contain_text('NVS test failure')
                assert page.evaluate('window.simSerialCommands') == ['hello','hello','configure']
                assert api.get('/api/sensors/devices').json()==[]
                page.evaluate('window.simSaveFailure=false')
                page.evaluate('window.originalDateNow=Date.now;Date.now=()=>window.originalDateNow()+315360000000')
                with page.expect_response(base + firmware_url + '/esp32-c3-factory.bin') as image:
                    page.click('#usb-flash')
                assert image.value.ok
                expect(page.locator('#usb-log')).to_contain_text('Тестовая запись прошивки')
                expect(page.locator('#usb-close')).to_be_disabled()
                assert page.locator('#usb-log').evaluate("""log=>{
                    const dialog=log.closest('dialog').getBoundingClientRect(), bounds=log.getBoundingClientRect();
                    return bounds.top>=dialog.top-1&&bounds.bottom<=dialog.bottom+1;
                }""")
                verify_log_follow(page, 'usb-log', 'lines=>window.emitFlashLog(lines)')
                page.locator('#usb-log-tools input').fill('Проверка журнала 50')
                expect(page.locator('#usb-log-matches')).to_contain_text('Проверка журнала 50')
                expect(page.locator('#usb-log-matches')).not_to_contain_text('Проверка журнала 49')
                page.locator('#usb-log-tools input').fill('')
                expect(page.locator('#usb-log-matches')).to_be_hidden()
                page.evaluate('window.finishFlash()')
                expect(page.locator('#usb-status')).to_contain_text('Ожидаем подтверждения регистрации по Wi-Fi',timeout=30000)
                assert page.evaluate('window.simFlashed && !window.simFinished') is True
                saved=page.evaluate('window.savedUSB');assert abs(saved['epoch']-time.time())<30 and saved['ca']==certificate.decode('ascii')
                assert saved['ssid']=='School-IoT-2.4G' and saved['password']=='SchoolPassDemo2026'
                assert saved['dns_primary']=='10.1.1.10' and saved['dns_secondary']=='10.1.1.11'
                page.evaluate('Date.now=window.originalDateNow')
                assert saved['sensor_type']=='ds18b20' and saved['config']['measure_s']==60
                assert api.get('/api/sensors/defaults').json()['config']['measure_s']==75
                assert saved['config']['cutoff_mv']==saved['config']['wifi_min_mv']==3200
                assert saved['config']['ota_min_mv']==3300
                assert page.input_value('#usb-wifi-password')==''
                onboard=[json.loads(body) for url,body in requests if url.endswith('/api/sensors/onboard')]
                assert not onboard
                prepared=[json.loads(body) for url,body in requests if url.endswith('/api/sensors/usb/prepare')]
                assert len(prepared)==1 and 'ssid' not in prepared[0] and 'password' not in prepared[0]
                assert api.get('/api/sensors/claims').json()==[]
                assert api.get('/api/sensors/devices').json()==[]
                page.locator('#sensor-usb-dialog').evaluate('el=>el.scrollTop=0')
                page.screenshot(path=SCREENSHOTS/'termokontur-usb-ready-desktop.png')
                if '--screenshots' in sys.argv:
                    page.screenshot(path=str(ROOT/'docs/sensors/images/11-usb-authorized.jpg'),type='jpeg',quality=85)
                result=page.evaluate('window.radioConnect()');assert result['ack_seq']==2
                expect(page.locator('#usb-status')).to_contain_text('Сервер подтвердил регистрацию по Wi-Fi')
                assert len(api.get('/api/sensors/devices').json())==1
                page.click('#usb-close')
                other_room=api.post('/api/rooms',json={'building':'Демо: школа','name':'Кабинет 102'}).json()
                page.click('#sensor-refresh')
                expect(page.locator('.sensor-card strong')).to_contain_text('Данные получены')
                expect(page.locator('#tk-sensor-empty')).to_be_hidden()
                page.select_option('#tk-sensor-view','table')
                expect(page.locator('#tk-sensor-rows tr')).to_contain_text('Данные получены')
                page.select_option('#tk-sensor-view','cards')
                expect(page.locator('.sensor-card')).to_be_visible()
                expect(page.locator('.tk-sensor-temperature')).to_contain_text('21,5')
                page.fill('#tk-sensor-search','нет такого датчика')
                expect(page.locator('#tk-sensor-no-match')).to_be_visible()
                expect(page.locator('.sensor-card')).to_be_hidden()
                page.select_option('#tk-sensor-view','table')
                expect(page.locator('#tk-sensor-rows tr')).to_be_hidden()
                page.fill('#tk-sensor-search','Кабинет 101')
                expect(page.locator('#tk-sensor-rows tr')).to_be_visible()
                page.fill('#tk-sensor-search','')
                page.select_option('#tk-sensor-view','cards')
                page.click('[data-tab="overview"]')
                page.click('#refresh')
                expect(page.locator('#avg-today')).to_contain_text('21,5')
                expect(page.locator('#history-content')).to_be_visible()
                for mode in ('light','dark'):
                    page.evaluate("(mode)=>window.termokonturTheme.setPreference(mode)",mode)
                    page.evaluate("window.scrollTo(0,0)")
                    page.screenshot(path=SCREENSHOTS/f'termokontur-sensors-live-overview-{mode}.png',full_page=True)
                page.evaluate("window.termokonturTheme.setPreference('light')")
                page.click('[data-tab="sensors"]')
                expect(page.locator('.sensor-card')).to_be_visible()
                # Rejected reconfiguration must leave the previous USB settings in place.
                for omit_provisioned in (False, True):
                    page.evaluate('(value)=>window.simOmitProvisioned=value',omit_provisioned)
                    page.click('#sensor-usb-open')
                    page.fill('#usb-name','Демо: изменение настроек')
                    page.select_option('#usb-room',str(other_room['id']))
                    page.select_option('#usb-type','ds18b20')
                    page.fill('#usb-ssid','Other-Network')
                    expect(page.locator('#usb-wifi-password')).to_be_empty()
                    page.click('#usb-configure')
                    expect(page.locator('#usb-status')).to_contain_text('Смените помещение в карточке датчика')
                    assert page.evaluate('window.savedUSB')==saved
                    page.click('#usb-close')
                page.locator('.sensor-card').get_by_role('button', name='Открыть').click()
                expect(page.locator("#sensor-detail")).to_be_visible()
                page.screenshot(path=SCREENSHOTS/"termokontur-sensors-master-detail.png")
                page.click("#tk-sensor-close")
                expect(page.locator("#sensor-detail")).to_be_hidden()
                page.locator('.sensor-card').get_by_role('button', name='Открыть').click()
                page.locator('#sensor-detail summary').filter(has_text='Обновление прошивки').click()
                page.select_option('#sensor-firmware', f'bundled:{version}')
                with page.expect_response(lambda r: r.url.endswith(f'/ota?bundled_version={version}')) as ota:
                    page.get_by_role('button', name='Назначить обновление').click()
                assert ota.value.ok
                expect(page.locator('#toast-message')).to_have_text('Обновление назначено',timeout=30000)
                # A request from another self-keyed device appears as pending, not authorized.
                private,ident=fixtures.identity();ident['hardware_id']='1123456789ab'
                signed=fixtures.proof(api,private,ident)
                pending = api.post('/api/sensors/auth/prove', json=signed).json()
                assert pending['status'] == 'pending'
                refresh = page.locator('#sensor-refresh')
                refresh.click()
                expect(refresh).to_be_enabled()
                claims = page.locator('#sensor-claims-panel')
                expect(claims).to_be_visible()
                claims.get_by_role('textbox', name='Название датчика').fill('Демо: заявка по сети')
                with page.expect_response(lambda r: r.url.endswith(f"/claims/{pending['fingerprint']}/approve")) as approval:
                    claims.get_by_role('button', name='Разрешить').click()
                assert approval.value.ok
                expect(claims).to_be_hidden()
                for width,height in [(1440,1100),(390,844)]:
                    page.set_viewport_size({'width':width,'height':height})
                    page.click('#sensor-defaults-open')
                    expect(defaults).to_be_visible()
                    expect(defaults.locator('[name="password"]')).to_be_empty()
                    expect(defaults.locator('[name="clear_password"]')).to_be_visible()
                    assert defaults.evaluate('el=>el.scrollWidth<=el.clientWidth+1')
                    page.click('#sensor-defaults-close')
                    page.click('#sensor-usb-open')
                    expect(page.locator('#sensor-usb-dialog')).to_be_visible();assert page.evaluate('document.documentElement.scrollWidth <= innerWidth+1')
                    assert page.locator('#sensor-usb-dialog').evaluate('el=>el.scrollWidth<=el.clientWidth+1')
                    expect(page.locator('#usb-log-panel')).to_be_hidden()
                    page.screenshot(path=SCREENSHOTS/f'termokontur-usb-{width}.png');page.click('#usb-close')
                page.set_viewport_size({'width':1440,'height':1100})
                page.get_by_role('link', name='Отладка прошивки').click()
                expect(page.get_by_role('heading', name='Отладка прошивки')).to_be_visible()
                expect(page.locator('#debug-connection')).to_have_attribute('data-state','idle')
                for theme in ('light','dark'):
                    page.evaluate('(theme)=>window.termokonturTheme.setPreference(theme)',theme)
                    for width in (320,390,768,1024,1440,1920):
                        page.set_viewport_size({'width':width,'height':900})
                        assert page.evaluate('document.documentElement.scrollWidth<=innerWidth+1'), (theme,width)
                        assert page.locator('.firmware-debug-panel').evaluate_all('els=>els.every(el=>el.scrollWidth<=el.clientWidth+1)'), (theme,width)
                        assert page.locator('.debug-console').is_visible()
                        if width>=1100:
                            assert page.locator('.debug-console').bounding_box()['x'] > page.locator('.debug-diagnostics').bounding_box()['x']
                        else:
                            assert page.locator('.debug-console').bounding_box()['y'] < page.locator('.debug-acceptance').bounding_box()['y']
                        if width in (390,1440):
                            page.screenshot(path=SCREENSHOTS/f'termokontur-sensors-debug-{theme}-{width}.png',full_page=True)
                page.set_viewport_size({'width':1440,'height':1100})
                page.evaluate("window.termokonturTheme.setPreference('light')")
                page.click('#debug-connect')
                expect(page.locator('#debug-connection')).to_have_attribute('data-state','usb')
                expect(page.locator('#debug-hardware')).to_have_text('0123456789ab')
                expect(page.locator('#debug-result')).to_contain_text(version)
                page.click('#debug-measure')
                expect(page.locator('#debug-temperature')).to_have_text('21,5 °C')
                expect(page.locator('#debug-humidity')).to_have_text('44,2 %')
                expect(page.locator('#debug-battery')).to_have_text('3,95 В')
                expect(page.locator('#debug-stats')).to_contain_text('Успешно: 1')
                page.click('#debug-auto')
                expect(page.locator('#debug-stats')).to_contain_text('Успешно: 2')
                expect(page.locator('#debug-boot')).to_be_disabled()
                page.click('#debug-auto')
                expect(page.locator('#debug-auto')).to_have_text('Запустить автозамер')
                expect(page.locator('#debug-wifi-details')).to_be_hidden()
                page.click('#debug-wifi')
                expect(page.locator('#debug-wifi-details')).to_be_visible()
                expect(page.locator('#debug-wifi-ssid')).to_have_text('Termokontur-1234')
                assert page.locator('#debug-wifi-password').text_content() == ' Wi-Fi <demo> & pass  '
                expect(page.locator('#debug-log')).to_contain_text('SETUP password: [скрыт]')
                expect(page.locator('#debug-log')).not_to_contain_text('masked-test-password')
                verify_log_follow(page, 'debug-log', 'lines=>window.emitSensorLog(lines)')
                page.evaluate('window.emitSensorLog(["E (123) test: failed", "W (124) test: caution"])')
                page.locator('#debug-log-tools select').select_option('error')
                expect(page.locator('#debug-log-matches')).to_contain_text('E (123) test: failed')
                expect(page.locator('#debug-log-matches')).not_to_contain_text('W (124) test: caution')
                page.locator('#debug-log-tools select').select_option('')
                expect(page.locator('#debug-log-matches')).to_be_hidden()
                expect(page.locator('#debug-log-follow')).to_have_attribute('data-state','following')
                page.locator('#debug-log').evaluate('el=>{el.scrollTop=0}')
                expect(page.locator('#debug-log-follow')).to_have_attribute('data-state','paused')
                page.click('#debug-log-end')
                expect(page.locator('#debug-log-follow')).to_have_attribute('data-state','following')
                for theme in ('light','dark'):
                    page.evaluate('(theme)=>window.termokonturTheme.setPreference(theme)',theme)
                    page.screenshot(path=SCREENSHOTS/f'termokontur-sensors-debug-connected-{theme}.png',full_page=True)
                page.evaluate("window.termokonturTheme.setPreference('light')")
                with page.expect_download() as debug_log:
                    page.click('#debug-save')
                saved_log = debug_log.value.path().read_text(encoding='utf-8')
                assert 'Пробный замер' in saved_log
                assert 'masked-test-password' not in saved_log and 'Wi-Fi <demo> & pass' not in saved_log
                assert all('Wi-Fi <demo> & pass' not in body for _, body in requests)
                page.click('#debug-wifi')
                expect(page.locator('#debug-wifi-details')).to_be_hidden()
                expect(page.locator('#debug-wifi-password')).to_be_empty()
                page.click('#debug-wifi')
                expect(page.locator('#debug-wifi-details')).to_be_visible()
                page.locator('#debug-boot-options summary').click()
                expect(page.locator('#debug-boot-duration')).to_be_disabled()
                page.click('#debug-boot')
                expect(page.locator('#debug-result')).to_contain_text('коротко нажмите BOOT в течение 5 мин.')
                expect(page.locator('#debug-measure')).to_be_disabled()
                expect(page.locator('#debug-auto')).to_be_disabled()
                expect(page.locator('#debug-wifi-details')).to_be_hidden()
                page.evaluate('window.simPressBoot()')
                expect(page.locator('#debug-result')).to_have_text('Сервер подтвердил получение замера.')
                expect(page.locator('#debug-log')).to_contain_text('BOOT: Сервер подтвердил получение замера.')
                page.click('#debug-disconnect')
                expect(page.locator('#debug-connect')).to_be_enabled()
                expect(page.locator('#debug-wifi-details')).to_be_hidden()
                expect(page.locator('#debug-wifi-password')).to_be_empty()
                page.evaluate("window.simDebugFirmware='1.5.34'")
                page.click('#debug-connect')
                expect(page.locator('#debug-firmware')).to_have_text('1.5.34')
                expect(page.locator('#debug-boot-duration')).to_be_enabled()
                page.select_option('#debug-boot-duration','900')
                page.check('#debug-boot-continuous')
                page.uncheck('#debug-boot-send')
                page.uncheck('#debug-boot-preserve')
                page.click('#debug-boot')
                expect(page.locator('#debug-result')).to_contain_text('15 мин.')
                expect(page.locator('#debug-result')).to_contain_text('повторять нажатия')
                assert page.evaluate('window.simBootRequest.duration_s')==900
                assert page.evaluate('window.simBootRequest.continuous') is True
                assert page.evaluate('window.simBootRequest.send_now') is False
                assert page.evaluate('window.simBootRequest.preserve_schedule') is False
                page.evaluate('window.simPressBoot()')
                expect(page.locator('#debug-temperature')).to_have_text('22,1 °C')
                expect(page.locator('#debug-result')).to_contain_text('без сохранения и отправки')
                page.evaluate('window.simPressBoot()')
                page.click('#debug-disconnect')
                expect(page.locator('#debug-connect')).to_be_enabled()
                page.evaluate('window.simDebugFirmware=null')
                page.click('#debug-connect-uart')
                expect(page.locator('#debug-connection')).to_contain_text('UART0 подключён')
                expect(page.locator('#debug-connection')).to_have_attribute('data-state','uart')
                expect(page.locator('#debug-command-on-wake')).to_be_checked()
                assert page.evaluate('window.simSerialOptions') == {}
                assert page.evaluate('window.simSerialCommands') == []
                page.fill('#debug-command', 'status')
                page.click('#debug-command-send')
                expect(page.locator('#debug-command-state')).to_contain_text('ожидает пробуждения')
                page.evaluate('window.emitSensorLog(["TK WAKE wake_source=timer rtc_state=retained"])')
                expect(page.locator('#debug-log')).to_contain_text('TK WAKE wake_source=timer')
                assert page.evaluate('window.simSerialCommands') == []
                page.evaluate('window.emitSensorLog(["TK READY uart0=1 usb=0 window_ms=350", "TK READY uart0=1 usb=0 window_ms=350"])')
                expect(page.locator('#debug-command-state')).to_have_text('Ответ получен.')
                expect(page.locator('#debug-log')).to_contain_text('status → {"wake_source":"timer","rtc_state":"retained"}')
                assert page.evaluate('window.simSerialCommands') == ['status']
                page.fill('#debug-command', 'reboot')
                page.click('#debug-command-send')
                page.click('#debug-command-cancel')
                expect(page.locator('#debug-command-state')).to_have_text('Ожидание отменено.')
                page.evaluate('window.emitSensorLog(["TK READY uart0=1 usb=0 window_ms=350", "TK SLEEP seconds=1800"])')
                expect(page.locator('#debug-log')).to_contain_text('TK SLEEP seconds=1800')
                assert page.evaluate('window.simSerialCommands') == ['status']

                bench_room=api.post('/api/rooms',json={'building':'Демо: школа','name':'Тест доставки'}).json()
                bench=api.post('/api/sensors/devices',json={'name':'Стенд UART0','room_id':bench_room['id']}).json()
                enrollment=api.post('/api/sensors/enroll',json={'device_id':bench['device_id'],'code':bench['code'],
                    'model':'c3-sht40-v1','sensor_type':'sht4x','hardware_id':'4423456789ab'})
                assert enrollment.is_success, enrollment.text
                page.evaluate('fixture=>window.simDelivery=fixture',{'id':bench['device_id'],'token':enrollment.json()['token'],
                    'next':1,'ack':1,'pending':[]})
                page.click('#debug-delivery-start')
                expect(page.locator('#debug-delivery-state')).to_contain_text('Ждём пробуждения')
                page.click('#debug-delivery-stop')
                expect(page.locator('#debug-delivery-state')).to_have_text('Проверка остановлена.')
                assert page.evaluate('window.simSerialCommands') == ['status']
                page.click('#debug-delivery-start')
                expect(page.locator('#debug-delivery-state')).to_contain_text('Ждём пробуждения')
                page.evaluate('window.emitSensorLog(["TK READY uart0=1 usb=0 window_ms=350"])')
                expect(page.locator('#debug-delivery-state')).to_have_text(
                    'Сразу подтверждено 2 из 3 записей. С повторной доставкой — 3 из 3.')
                expect(page.locator('#debug-delivery-results li').nth(1)).to_contain_text('Сбой на этапе TCP')
                expect(page.locator('#debug-delivery-results li').nth(1)).to_contain_text('Запись догружена')
                expect(page.locator('#debug-delivery-summary')).to_contain_text('Повторы — HTTPS 1, Wi-Fi 0, замеры 1')
                expect(page.locator('#debug-delivery-summary')).to_contain_text('TCP 1')
                records=api.get(f"/api/sensors/devices/{bench['device_id']}/records").json()
                assert [row['seq'] for row in records] == [3, 2, 1]
                options=page.locator('#debug-delivery-cycles option')
                assert options.all_text_contents() == ['3', '10', '30']
                page.select_option('#debug-delivery-cycles', '10')
                page.click('#debug-delivery-start')
                expect(page.locator('#debug-delivery-state')).to_contain_text('Ждём пробуждения')
                page.evaluate('window.emitSensorLog(["TK READY uart0=1 usb=0 window_ms=350"])')
                expect(page.locator('#debug-delivery-summary')).to_contain_text('Циклы 10/10')
                expect(page.locator('#debug-delivery-results li')).to_have_count(10)
                expect(page.locator('#debug-delivery-state')).to_have_text('Сразу подтверждено 10 из 10 записей.')
                page.click('#debug-disconnect')
                assert page.evaluate('document.documentElement.scrollWidth <= innerWidth+1')
                assert not errors,errors
                browser.close()
            print('Browser/API passed: bundled firmware, simulated USB flash, UART delivery and recovery, signed ingest, and desktop/mobile layout. Physical USB not tested.')
        finally:
            server.terminate();server.wait(timeout=10)
