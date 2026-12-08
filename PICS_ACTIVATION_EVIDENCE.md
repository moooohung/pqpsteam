# PICS activation evidence

Read-only ASF IPC probe from the server on 2026-12-08. The command reads the IPC password internally and prints package IDs and restriction fields only. It submits no activation, redemption, or purchase command.

```bash
sudo install -o asf -g asf -m 700 deploy/read-pics-activation-fields.mjs /tmp/read-pics-activation-fields.mjs
sudo -u asf node /tmp/read-pics-activation-fields.mjs 275453 37431 255339 441693 335569
sudo rm -f /tmp/read-pics-activation-fields.mjs
```

The observed fields were:

```text
275453: allowcrossregiontradingandgifting=false allowpurchasefromrestrictedcountries=1 purchaserestrictedcountries=KR TH MY ID HK TW SG
37431: allowpurchasefromrestrictedcountries=1 onlyallowrunincountries=TW IN purchaserestrictedcountries=TW IN
255339: allowcrossregiontradingandgifting=false allowpurchasefromrestrictedcountries=1 onlyallowrunincountries=BR AM AZ BY GE KZ KG MD RU TJ TM UZ UA CN JP HK TH MO purchaserestrictedcountries=BR AM AZ BY GE KZ KG MD RU TJ TM UZ UA CN JP HK TH MO
441693: allowpurchasefromrestrictedcountries=1 onlyallowrunincountries=BR AM AZ BY GE KZ KG MD RU TJ TM UZ UA purchaserestrictedcountries=BR AM AZ BY GE KZ KG MD RU TJ TM UZ UA
335569: allowcrossregiontradingandgifting=false allowpurchasefromrestrictedcountries=1 onlyallowrunincountries=AM AZ BY BR CN GE ID KZ KG MY MD PH RU TJ TM UA UZ VN KR TH purchaserestrictedcountries=AM AZ BY BR CN GE ID KZ KG MY MD PH RU TJ TM UA UZ VN KR TH
```

Package 275453 proves that purchase fields can exist without a run restriction. The other responses prove the separate `onlyallowrunincountries` field. SteamDB's package key list names the corresponding deny field `prohibitrunincountries` and the newer fields `onlyallowincountries` and `allowrunincountries`. The deny and newer fields were not present in these responses, so the parser fails closed if they appear instead of guessing their semantics.

Sources:

- https://steamdb.info/admin/keynames/subs/
- https://github.com/JustArchiNET/ArchiSteamFarm/wiki/faq-fr-fr
